//! Layout for small, typed, transient voice controls.
use super::*;
use crate::speaker::NAMES;
const W: f32 = 388.;
const EDGE: f32 = 21.;
const RULE: Rgb = [76, 97, 123];
const MINT: Rgb = [143, 246, 202];

pub(super) fn fit(font: &Font, text: &str, size: f32, available: f32) -> String {
    if width(font, text, size) <= available {
        return text.into();
    }
    let mut label = String::new();
    let mut x = width(font, "…", size);
    for ch in text.chars() {
        x += font.metrics(ch, size).advance_width;
        if x > available {
            break;
        }
        label.push(ch);
    }
    label.push('…');
    label
}

fn right(font: &Font, s: &mut Surface, text: &str, x: f32, y: f32, size: f32, color: Rgb) {
    draw(font, s, text, [x - width(font, text, size), y], size, color)
}

fn cap_lines(
    font: &Font,
    mut lines: Vec<String>,
    max_lines: usize,
    size: f32,
    available: f32,
) -> Vec<String> {
    if lines.len() <= max_lines {
        return lines;
    }
    lines.truncate(max_lines);
    if let Some(last) = lines.last_mut() {
        let mut trimmed = String::new();
        let mut x = width(font, "…", size);
        for ch in last.chars() {
            x += font.metrics(ch, size).advance_width;
            if x > available {
                break;
            }
            trimmed.push(ch);
        }
        *last = format!("{}…", trimmed.trim_end());
    }
    lines
}

fn percent_bar_bounds(key_width: f32, value_width: f32) -> Option<(f32, f32)> {
    let x = (EDGE + key_width + 16.).max(130.);
    let right_limit = W - EDGE - value_width.max(43.) - 12.;
    let w = right_limit - x;
    (w >= 20.).then_some((x, w))
}

impl Painter {
    fn sheet(
        &self,
        scale: f32,
        title: &str,
        aside: &str,
        accent: Rgb,
        body: f32,
        footer: &str,
    ) -> Surface {
        let lines = wrap(self.face, footer, 14., W - 2. * EDGE);
        let h = 54. + body + 32. + lines.len() as f32 * 19.;
        let mut s = Surface::new(
            (W * scale).round() as usize,
            (h * scale).round() as usize,
            scale,
        );
        s.rect([0., 0., W, h], 20., [101, 127, 158], 164);
        s.rect([1., 1., W - 2., h - 2.], 19., [13, 20, 32], 249);
        for (i, length) in [6., 12., 18., 10., 5.].into_iter().enumerate() {
            s.rect(
                [EDGE + i as f32 * 3.8, 26. - length / 2., 2.4, length],
                1.2,
                accent,
                255,
            );
        }
        draw(self.face, &mut s, title, [47., 32.], 17., accent);
        right(self.face, &mut s, aside, W - EDGE, 31., 13., DIM);
        let y = 54. + body;
        s.rect([EDGE, y, W - 2. * EDGE, 1.], 0., RULE, 115);
        for (i, line) in lines.iter().enumerate() {
            draw(
                self.face,
                &mut s,
                line,
                [EDGE, y + 26. + i as f32 * 19.],
                14.,
                DIM,
            );
        }
        s
    }

    fn numbered(&self, s: &mut Surface, location: &str, first: usize, labels: &[String]) {
        let window = fit(self.face, location, 14., W - EDGE * 2.);
        draw(self.face, s, &window, [EDGE, 67.], 14., DIM);
        for (i, label) in labels.iter().enumerate() {
            let y = 103. + 37. * i as f32;
            s.rect([EDGE, y - 18., 31., 25.], 7., [34, 53, 78], 255);
            let number = (first + i).to_string();
            let size = match number.len() {
                0..=2 => 14.,
                3 => 12.,
                _ => 10.,
            };
            draw(
                self.mono,
                s,
                &number,
                [EDGE + 15.5 - width(self.mono, &number, size) / 2., y],
                size,
                ICE,
            );
            let value = fit(self.face, label, 16., W - EDGE * 2. - 45.);
            draw(self.face, s, &value, [EDGE + 44., y], 16., WHITE);
        }
    }

    pub(super) fn panel(&self, reply: &Reply, scale: f32) -> Option<Surface> {
        match &reply.view {
            View::Outcome {
                task,
                goal,
                success,
                more,
                ..
            } => {
                let message = reply.text.split_once('\n')?.1;
                let (label, accent) = if *success {
                    ("Finished", MINT)
                } else {
                    ("Failed", AMBER)
                };
                let footer = if *more {
                    "Say “Read more” or “Explain that result”"
                } else if *success {
                    "Say “Explain that result” or “Show tasks”"
                } else {
                    "Say “Why did it fail?” or “Show tasks”"
                };
                let available = W - EDGE * 2.;
                let objective =
                    cap_lines(self.face, wrap(self.face, goal, 15., available), 2, 15., available);
                let max_rows = if objective.len() > 1 { 7 } else { 8 };
                let rows = cap_lines(
                    self.face,
                    wrap(self.face, message, 16., available),
                    max_rows,
                    16.,
                    available,
                );
                let mut s = self.sheet(
                    scale,
                    label,
                    &format!("Task {task}"),
                    accent,
                    22. * objective.len() as f32 + 23. * rows.len() as f32 + 15.,
                    footer,
                );
                let mut y = 68.;
                for row in objective {
                    draw(self.face, &mut s, &row, [EDGE, y], 15., ICE);
                    y += 22.;
                }
                y += 9.;
                for row in rows {
                    draw(self.face, &mut s, &row, [EDGE, y], 16., WHITE);
                    y += 23.;
                }
                Some(s)
            }
            View::Context {
                active,
                usage,
                memory,
                focus,
            } => {
                let hint = if usage.paused {
                    "Holding the current window. Say “Compress context” to trim it now."
                } else if focus.is_empty() {
                    "Say “Compress context around…” or “Extended context”"
                } else {
                    "Say “Read context summary” to review earlier details."
                };
                let mut s = self.sheet(
                    scale,
                    "Context",
                    &format!("Chat {active}  ·  Local"),
                    MINT,
                    172.,
                    hint,
                );
                let total = usage.capacity.max(1);
                let label = format!("{} of {total} tokens", usage.tokens);
                draw(self.face, &mut s, "Last prompt", [EDGE, 68.], 15., DIM);
                right(self.face, &mut s, &label, W - EDGE, 68., 16., WHITE);
                let len = W - 2. * EDGE;
                s.rect([EDGE, 82., len, 7.], 3.5, [50, 66, 86], 255);
                let input = len * usage.tokens as f32 / total as f32;
                let reserve = len * usage.reserved as f32 / total as f32;
                if input > 1. {
                    s.rect([EDGE, 82., input, 7.], 3., MINT, 255)
                }
                if reserve > 1. {
                    s.rect([W - EDGE - reserve, 82., reserve, 7.], 3., ICE, 255)
                }
                let recents = if usage.recent == 1 {
                    "1 turn".into()
                } else {
                    format!("{} turns", usage.recent)
                };
                let label = format!("{recents}  ·  {} excerpts", usage.excerpts);
                let saved = if usage.reduced > 0 {
                    format!("{} trimmed", usage.reduced)
                } else {
                    format!("{} reused", usage.reused)
                };
                let scope = if focus.is_empty() {
                    ("Memory", memory.clone())
                } else {
                    ("Focus", focus.clone())
                };
                for (i, (key, value)) in [
                    ("Included", label),
                    ("Reply space", format!("{} tokens", usage.reserved)),
                    ("Prompt tokens", saved),
                    scope,
                ]
                .iter()
                .enumerate()
                {
                    let y = 116. + i as f32 * 30.;
                    draw(self.face, &mut s, key, [EDGE, y], 14., DIM);
                    right(
                        self.face,
                        &mut s,
                        &fit(
                            self.face,
                            value,
                            14.,
                            len - width(self.face, key, 14.) - 12.,
                        ),
                        W - EDGE,
                        y,
                        14.,
                        WHITE,
                    );
                }
                Some(s)
            }
            View::VoiceReport {
                report,
                name_required,
            } => {
                let mut s = self.sheet(
                    scale,
                    "Voice diagnostics",
                    if *name_required {
                        "Name required"
                    } else {
                        "Name optional"
                    },
                    MINT,
                    if report.latest.is_some() { 222. } else { 98. },
                    report
                        .warnings
                        .advice()
                        .unwrap_or("This session only. Say “Clear voice diagnostics”"),
                );
                let right_edge = W - EDGE;
                let y = if let Some(t) = report.latest {
                    let value = |d: std::time::Duration| {
                        if d.is_zero() {
                            "0 ms".into()
                        } else if d.as_millis() == 0 {
                            "<1 ms".into()
                        } else if d.as_secs() >= 10 {
                            format!("{:.1} s", d.as_secs_f64())
                        } else {
                            format!("{} ms", d.as_millis())
                        }
                    };
                    draw(
                        self.face,
                        &mut s,
                        "End of speech to orb",
                        [EDGE, 73.],
                        16.,
                        WHITE,
                    );
                    right(
                        self.mono,
                        &mut s,
                        &value(t.total),
                        right_edge,
                        74.,
                        20.,
                        MINT,
                    );
                    let stages = [
                        ("Wait for quiet", t.endpoint),
                        ("Queue", t.queue),
                        (
                            if t.reused { "Use preview" } else { "Recognize" },
                            t.recognition,
                        ),
                        ("Route", t.routing),
                        ("Deliver to orb", t.handoff),
                    ];
                    for (i, (label, duration)) in stages.into_iter().enumerate() {
                        let y = 102. + 22. * i as f32;
                        draw(self.face, &mut s, label, [EDGE, y], 14., DIM);
                        let fraction =
                            duration.as_secs_f32() / t.total.as_secs_f32().max(f32::EPSILON);
                        s.rect([134., y - 7., 130., 4.], 2., [48, 66, 84], 255);
                        if fraction > 0. {
                            s.rect(
                                [134., y - 7., (130. * fraction).clamp(2., 130.), 4.],
                                2.,
                                ICE,
                                255,
                            );
                        }
                        right(
                            self.mono,
                            &mut s,
                            &value(duration),
                            right_edge,
                            y,
                            14.,
                            WHITE,
                        );
                    }
                    207.
                } else {
                    draw(
                        self.face,
                        &mut s,
                        "No previous voice timing",
                        [EDGE, 64.],
                        16.,
                        WHITE,
                    );
                    80.
                };
                s.rect([EDGE, y, W - EDGE * 2., 1.], 0., RULE, 115);
                for (i, (label, n)) in [
                    ("No wake name", report.no_name),
                    ("Other assistant", report.elsewhere),
                    ("No clear words", report.blank),
                    ("Audio errors", report.lost),
                ]
                .into_iter()
                .enumerate()
                {
                    let x = EDGE + (i % 2) as f32 * 181.;
                    let baseline = y + 25. + (i / 2) as f32 * 27.;
                    draw(self.face, &mut s, label, [x, baseline], 14., DIM);
                    let count = if n > 9999 {
                        "9999+".to_string()
                    } else {
                        n.to_string()
                    };
                    right(
                        self.mono,
                        &mut s,
                        &count,
                        x + 165.,
                        baseline,
                        14.,
                        if i == 3 && n > 0 { AMBER } else { WHITE },
                    );
                }
                Some(s)
            }
            View::Facts { rows, hint } => {
                let accent =
                    if matches!(reply.card, Card::Memory | Card::Conversation | Card::Skill) {
                        MINT
                    } else {
                        ICE
                    };
                let aside = match reply.card {
                    Card::Memory => "On device",
                    Card::Skill => "Mnemosyne",
                    _ => "",
                };
                let mut s = self.sheet(
                    scale,
                    reply.card.title(),
                    aside,
                    accent,
                    rows.len() as f32 * 32. + 5.,
                    hint,
                );
                for (i, (key, value)) in rows.iter().enumerate() {
                    let y = 68. + i as f32 * 32.;
                    draw(self.face, &mut s, key, [EDGE, y], 15., DIM);
                    let key_w = width(self.face, key, 15.);
                    let max = W - EDGE * 2. - key_w - 18.;
                    let value = fit(self.face, value, 15.5, max);
                    let val_w = width(self.face, &value, 15.5);
                    right(self.face, &mut s, &value, W - EDGE, y, 15.5, WHITE);
                    if let Some(n) = value.strip_suffix('%').and_then(|v| v.parse::<u16>().ok())
                        && let Some((x, w)) = percent_bar_bounds(key_w, val_w)
                    {
                        let full = if *key == "Speed" { 150 } else { 100 };
                        s.rect([x, y - 7., w, 4.], 2., [50, 66, 86], 255);
                        s.rect(
                            [x, y - 7., w * n.min(full) as f32 / full as f32, 4.],
                            2.,
                            accent,
                            255,
                        );
                    }
                }
                Some(s)
            }
            View::Tasks(page) | View::Plan { page, .. } => {
                use crate::store::Status;
                let hi = (page.first + page.rows.len()).saturating_sub(1);
                let aside = format!("{}–{hi} of {}", page.first, page.total);
                let id = page.rows.first()?.id;
                let planning = matches!(reply.view, View::Plan { .. });
                let tail = if hi < page.total {
                    "More tasks".to_owned()
                } else if page.first > 1 {
                    "Previous tasks".to_owned()
                } else {
                    format!("Review task {id}")
                };
                let hint = if planning {
                    let action = if hi < page.total {
                        "Next page".to_string()
                    } else if let Some(item) = page.rows.iter().find(|i| i.status == Status::Paused)
                    {
                        format!("Work on item {}", item.id)
                    } else if let Some(active) =
                        page.rows.iter().find(|i| i.state.starts_with("Task "))
                    {
                        format!("Read result for item {}", active.id)
                    } else {
                        "Add to my plan".to_string()
                    };
                    format!("Say “Read item {id}” or “{action}”")
                } else {
                    format!("Say “Read task {id}” or “{tail}”")
                };
                let mut s = self.sheet(
                    scale,
                    page.title,
                    &aside,
                    ICE,
                    52. * page.rows.len() as f32,
                    &hint,
                );
                for (i, item) in page.rows.iter().enumerate() {
                    let y = 66. + i as f32 * 52.;
                    let color = match item.status {
                        Status::Paused if planning && item.role == "High" => AMBER,
                        Status::Finished => MINT,
                        Status::Failed | Status::Review | Status::Unconfirmed => AMBER,
                        Status::Paused | Status::Cancelled => DIM,
                        _ => ICE,
                    };
                    let branch = item.parent.is_some();
                    let x = EDGE + if branch { 18. } else { 0. };
                    if branch {
                        s.rect([EDGE + 2., y - 15., 1.5, 18.], 0., RULE, 190);
                        s.rect([EDGE + 2., y + 2., 10., 1.5], 0., RULE, 190);
                    }
                    s.rect([x, y - 9., 7., 7.], 3.5, color, 255);
                    let mut label = if planning {
                        format!("Item {} · {} priority", item.id, item.role)
                    } else {
                        format!("Task {} · {}", item.id, item.role)
                    };
                    if let Some(p) = item.parent
                        && !page.rows[..i].iter().any(|r| r.id == p)
                    {
                        label = format!("Task {} · for {p}", item.id);
                    }
                    let label = fit(self.face, &label, 13.5, 158.);
                    draw(self.face, &mut s, &label, [x + 14., y], 13.5, DIM);
                    let state = fit(
                        self.face,
                        &item.state,
                        13.5,
                        W - EDGE - x - 28. - width(self.face, &label, 13.5),
                    );
                    right(self.face, &mut s, &state, W - EDGE, y, 13.5, color);
                    let goal = fit(
                        self.face,
                        &item.goal.replace(['\n', '\r', '\t'], " "),
                        16.,
                        W - EDGE - x - 14.,
                    );
                    draw(self.face, &mut s, &goal, [x + 14., y + 22.], 16., WHITE);
                }
                Some(s)
            }
            View::Controls(page) => {
                let hi = (page.first + page.labels.len()).saturating_sub(1);
                let aside = format!("{}–{} of {}", page.first, hi, page.total);
                let tail = if page.fields {
                    if page.more() {
                        "More fields"
                    } else if page.first > 1 {
                        "Previous fields"
                    } else {
                        "Show fields"
                    }
                } else if page.more() {
                    "More controls"
                } else if page.first > 1 {
                    "Previous controls"
                } else {
                    "Show controls"
                };
                let verb = if page.fields {
                    "Focus field"
                } else {
                    "Click control"
                };
                let footer = format!("Say “{verb} {}” or “{tail}”", page.first);
                let mut s = self.sheet(
                    scale,
                    if page.fields {
                        "Text fields"
                    } else {
                        "Controls"
                    },
                    &aside,
                    ICE,
                    36. + page.labels.len() as f32 * 37.,
                    &footer,
                );
                self.numbered(&mut s, &page.window, page.first, &page.labels);
                Some(s)
            }
            View::Question {
                label,
                goal,
                text,
                choices,
                hint,
            } => {
                let available = W - 2. * EDGE;
                let shown_choices = &choices[..choices.len().min(5)];
                let row_step = if shown_choices.len() >= 4 { 30. } else { 36. };
                let lead = if goal.is_some() { 29. } else { 0. };
                let footer_h = wrap(self.face, hint, 14., available).len() as f32 * 19.;
                let text_budget = (350.
                    - 86.
                    - footer_h
                    - lead
                    - shown_choices.len() as f32 * row_step
                    - 8.)
                    .max(22.);
                let max_lines = ((text_budget / 22.).floor() as usize).clamp(1, 4);
                let lines = cap_lines(
                    self.face,
                    wrap(self.face, text, 17., available),
                    max_lines,
                    17.,
                    available,
                );
                let y0 = lead + lines.len() as f32 * 22. + 4.;
                let mut s = self.sheet(
                    scale,
                    "Question",
                    &fit(self.face, label, 13., 174.),
                    ICE,
                    y0 + shown_choices.len() as f32 * row_step + 4.,
                    hint,
                );
                if let Some(goal) = goal {
                    let summary = fit(self.face, goal, 15., available);
                    draw(self.face, &mut s, &summary, [EDGE, 64.], 15., ICE);
                }
                for (i, line) in lines.iter().enumerate() {
                    draw(
                        self.face,
                        &mut s,
                        line,
                        [EDGE, lead + 65. + 22. * i as f32],
                        17.,
                        WHITE,
                    );
                }
                for (i, value) in shown_choices.iter().enumerate() {
                    let y = 56. + y0 + row_step * i as f32;
                    s.rect([EDGE, y, 24., 24.], 7., ICE, 241);
                    draw(
                        self.face,
                        &mut s,
                        &(i + 1).to_string(),
                        [EDGE + 7., y + 17.],
                        14.,
                        [10, 24, 41],
                    );
                    let label = fit(self.face, value, 15., available - 38.);
                    draw(self.face, &mut s, &label, [EDGE + 35., y + 17.], 15., WHITE);
                }
                Some(s)
            }
            View::Folders(page)
            | View::Apps(page)
            | View::Website(page)
            | View::WebControls { page, .. } => {
                let position = if let View::WebControls { position, .. } = &reply.view {
                    *position
                } else {
                    page.first
                };
                let aside = if page.names.is_empty() {
                    "No matches".to_owned()
                } else {
                    format!(
                        "{}–{} of {}",
                        position,
                        position + page.names.len() - 1,
                        page.total
                    )
                };
                let mut s = self.sheet(
                    scale,
                    page.title,
                    &aside,
                    ICE,
                    36. + page.names.len() as f32 * 37.,
                    &page.hint,
                );
                self.numbered(&mut s, &page.location, page.first, &page.names);
                Some(s)
            }
            View::Process {
                console,
                accepts_input,
                task,
                terminal,
                seconds,
                program,
                folder,
                lines,
            } => {
                let aside = format!("Running  ·  {:02}:{:02}", seconds / 60, seconds % 60);
                let hint = if *accepts_input && *console {
                    "Ask about the prompt, send text or press a key".to_owned()
                } else if *accepts_input {
                    format!("Say “Send to terminal {terminal}” or “Close input”")
                } else {
                    format!("Say “Read the last lines” or “Stop task {task}”")
                };
                let mut s = self.sheet(
                    scale,
                    &format!("Terminal {terminal}"),
                    &aside,
                    MINT,
                    174.,
                    &hint,
                );
                draw(
                    self.face,
                    &mut s,
                    &format!("Task {task}"),
                    [EDGE, 66.],
                    14.,
                    WHITE,
                );
                let location = fit(self.face, folder, 14., 214.);
                right(self.face, &mut s, &location, W - EDGE, 66., 14., DIM);
                s.rect([13., 79., W - 26., 136.], 11., [6, 13, 24], 220);
                draw(self.mono, &mut s, "›", [EDGE + 3., 103.], 16., MINT);
                let command = fit(self.mono, program, 14., W - EDGE * 2. - 28.);
                draw(self.mono, &mut s, &command, [EDGE + 21., 103.], 14., WHITE);
                if lines.is_empty() {
                    draw(
                        self.face,
                        &mut s,
                        "Waiting for output…",
                        [EDGE + 3., 133.],
                        14.,
                        DIM,
                    );
                } else {
                    let visible = lines.len().min(5);
                    for (index, line) in lines.iter().take(visible).enumerate() {
                        let selected =
                            *console && (line.starts_with("▸ ") || line.starts_with("› "));
                        if selected {
                            s.rect(
                                [
                                    EDGE - 2.,
                                    114. + index as f32 * 18.5,
                                    W - EDGE * 2. + 4.,
                                    18.,
                                ],
                                5.,
                                MINT,
                                30,
                            );
                        }
                        let line = if selected {
                            line.trim_start_matches(['▸', '›']).trim_start()
                        } else {
                            line
                        };
                        let text = fit(self.mono, line, 12.5, W - EDGE * 2. - 8.);
                        draw(
                            self.mono,
                            &mut s,
                            &text,
                            [EDGE + 3., 128. + index as f32 * 18.5],
                            12.5,
                            if selected {
                                MINT
                            } else if index + 1 == visible {
                                WHITE
                            } else {
                                DIM
                            },
                        );
                    }
                }
                Some(s)
            }
            View::Models { items, total } => {
                let lo = items.first()?.number;
                let hi = items.last()?.number;
                let aside = if *total <= 4 {
                    "On device".to_string()
                } else {
                    format!("{lo}–{hi} of {total}")
                };
                let footer = if *total == 1 {
                    "Add a trusted Qwen3 GGUF file to your BurnOS models folder.".into()
                } else {
                    let sample = lo.max(2);
                    if hi < *total {
                        format!("Say “Use agent model {sample}” or “Next models”")
                    } else if lo > 1 {
                        format!("Say “Use chat model {sample}” or “Previous models”")
                    } else {
                        format!("Say “Use agent model {sample}” or “Use chat model {sample}”")
                    }
                };
                let mut s = self.sheet(
                    scale,
                    reply.card.title(),
                    &aside,
                    ICE,
                    items.len() as f32 * 54. + 2.,
                    &footer,
                );
                for (i, item) in items.iter().enumerate() {
                    let y = 50. + i as f32 * 54.;
                    let active = !item.assignment.is_empty();
                    if active {
                        s.rect([11., y - 2., W - 22., 51.], 11., [34, 60, 83], 150);
                    }
                    let (badge, color) = if active {
                        ([37, 81, 106], ICE)
                    } else {
                        ([36, 47, 64], DIM)
                    };
                    s.rect([EDGE, y + 10., 26., 26.], 13., badge, 255);
                    let index = item.number.to_string();
                    draw(
                        self.face,
                        &mut s,
                        &index,
                        [EDGE + (26. - width(self.face, &index, 14.)) / 2., y + 28.],
                        14.,
                        color,
                    );
                    let text = fit(self.face, &item.label, 16., W - 79.);
                    draw(self.face, &mut s, &text, [59., y + 20.], 16., WHITE);
                    draw(self.face, &mut s, &item.size, [59., y + 38.], 13., DIM);
                    right(
                        self.face,
                        &mut s,
                        item.assignment,
                        W - EDGE - 2.,
                        y + 38.,
                        13.,
                        MINT,
                    );
                }
                Some(s)
            }
            View::Voices { selected, preview } => {
                let aside = if preview.is_some() {
                    "Preview"
                } else {
                    "11 voices"
                };
                let tip = if preview.is_some() {
                    "Say “Keep this voice” or “Cancel preview”"
                } else {
                    "Say “Preview Bella” or “Use voice two”"
                };
                let mut s = self.sheet(scale, "Voice", aside, ICE, 6. * 34. + 4., tip);
                for (i, name) in NAMES.iter().enumerate() {
                    let (x, y) = (EDGE + (i % 2) as f32 * 178., 67. + (i / 2) as f32 * 34.);
                    let playing = preview == &Some(i);
                    if i == *selected || playing {
                        let (rgb, label) = if playing {
                            (ICE, "Preview")
                        } else {
                            (MINT, "Current")
                        };
                        s.rect([x - 7., y - 21., 168., 30.], 9., rgb, 28);
                        right(self.face, &mut s, label, x + 151., y - 1., 12., rgb);
                    }
                    let index = (i + 1).to_string();
                    right(self.mono, &mut s, &index, x + 17., y, 13., DIM);
                    draw(self.face, &mut s, name, [x + 28., y], 16., WHITE);
                }
                Some(s)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{harness::ModelRow, models::Selection};
    #[test]
    fn each_typed_panel_stays_inside_the_surface_on_both_sides_of_retina() -> Result<()> {
        let p = Profile::default();
        let painter = Painter::new()?;
        let weight = Selection::File {
            name: "W".repeat(72) + ".gguf",
            sha256: String::new(),
        };
        let choices = View::Models {
            items: vec![
                ModelRow::new(1, &Selection::BuiltIn, "523 MB".into(), &p),
                ModelRow::new(2, &weight, "8.5 GB".into(), &p),
                ModelRow::new(3, &weight, "9.9 GB".into(), &p),
                ModelRow::new(4, &weight, "10.5 GB".into(), &p),
            ],
            total: 12,
        };
        for scale in [1., 1.25, 1.5, 2., 3.] {
            for view in [
                View::settings(&p),
                View::voices(&p, Some(10)),
                choices.clone(),
                View::Tasks(crate::harness::TaskPage {
                    first: 97,
                    total: 100,
                    title: "Active agents",
                    rows: vec![
                        crate::harness::TaskRow {
                            id: u64::MAX,
                            role: "Subagent",
                            parent: Some(u64::MAX),
                            goal: "W".repeat(200),
                            state: "X".repeat(150),
                            status: crate::store::Status::Waiting
                        };
                        4
                    ],
                }),
                View::Process {
                    console: true,
                    accepts_input: true,
                    task: 938,
                    terminal: 12,
                    seconds: 126,
                    program: "cargo ".repeat(50),
                    folder: "Project/".repeat(40),
                    lines: vec!["sample output".repeat(40); 5],
                },
                View::Controls(crate::desktop::Controls {
                    fields: false,
                    window: "x".repeat(220),
                    first: 125,
                    total: 150,
                    labels: vec!["preview ".repeat(30); 4],
                }),
                sample_voice_report(),
                View::VoiceReport {
                    report: Default::default(),
                    name_required: false,
                },
                View::voice_preferences("W".repeat(35), "First local answer", "Detailed"),
                View::context(713, 38, 40, "Mnemosyne for explicit saves"),
                View::Outcome {
                    task: 42,
                    run: 1,
                    goal: "Long objective description ".repeat(40),
                    success: true,
                    more: true,
                },
                View::Question {
                    label: "Task 42".into(),
                    goal: Some("Long goal ".repeat(30)),
                    text: "Very detailed clarifying question ".repeat(25),
                    choices: (1..=8).map(|i| format!("Option {i} description")).collect(),
                    hint: "Say “Option one”, “Answer with …” or “Cancel”",
                },
                View::Question {
                    label: "Task 43".into(),
                    goal: None,
                    text: "Multi-line question without choices ".repeat(25),
                    choices: vec![],
                    hint: "Say your answer or “Cancel”",
                },
                View::Facts {
                    rows: vec![
                        ("Volume", "80%".into()),
                        ("Microphone gain level", "75%".into()),
                        ("Very long descriptive label for percentage metric", "90%".into()),
                    ],
                    hint: "Say “Set volume to 50 percent”",
                },
            ] {
                let r = Reply {
                    card: Card::Settings,
                    view,
                    delivery: Default::default(),
                    spoken: String::new(),
                    text: format!("Header\n{}", "Long result body text. ".repeat(40)),
                };
                let s = painter.panel(&r, scale).unwrap();
                assert!(
                    s.h as f32 / scale <= 350.,
                    "panel height {} exceeded 350 for {:?}",
                    s.h as f32 / scale,
                    r.view
                );
                assert_eq!(s.w, (W * scale).round() as usize);
                assert!(
                    s.pixels
                        .iter()
                        .all(|px| px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3])
                );
            }
        }
        assert!(
            width(
                painter.face,
                &fit(painter.face, &"W".repeat(128), 16., 270.),
                16.
            ) <= 270.
        );
        Ok(())
    }

    #[test]
    fn percent_bar_bounds_never_overlap_wide_keys_and_process_highlights_fifth_visible_line()
    -> Result<()> {
        let painter = Painter::new()?;
        let short_w = width(painter.face, "Volume", 15.);
        let val_w = width(painter.face, "80%", 15.5);
        let (x_short, w_short) = percent_bar_bounds(short_w, val_w).unwrap();
        assert_eq!(x_short, 130.);
        assert!(x_short >= EDGE + short_w + 16.);
        assert!(w_short >= 20.);

        let wide_w = width(painter.face, "Microphone gain level", 15.);
        let (x_wide, w_wide) = percent_bar_bounds(wide_w, val_w).unwrap();
        assert!(x_wide >= EDGE + wide_w + 16.);
        assert!(x_wide + w_wide <= W - EDGE - val_w - 12. + 0.01);

        let huge_w = width(
            painter.face,
            "An extraordinarily long facts row label exceeding available bar space",
            15.,
        );
        assert!(percent_bar_bounds(huge_w, val_w).is_none());

        // Compare 5 lines vs 8 lines in View::Process: the 5th visible line must
        // render with the same bright WHITE highlight in both cases.
        let make = |n: usize| Reply {
            card: Card::Terminal,
            view: View::Process {
                console: false,
                accepts_input: false,
                task: 1,
                terminal: 1,
                seconds: 5,
                program: "cargo test".into(),
                folder: "Burnos".into(),
                lines: (1..=n).map(|i| format!("line-{i} ######")).collect(),
            },
            delivery: Default::default(),
            spoken: String::new(),
            text: "Task 1".into(),
        };
        let exact_five = painter.panel(&make(5), 1.).unwrap();
        let eight_lines = painter.panel(&make(8), 1.).unwrap();
        assert_eq!(exact_five.pixels, eight_lines.pixels);
        Ok(())
    }
}
