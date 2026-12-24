//! Calculator has no editable field. Restrict reads to the static text in
//! StandardInputView, and invoke retained AX buttons in the same window.
use super::*;
use crate::desktop::calculator::{CHANGED, Progress, Step, UNVERIFIED};

pub(super) struct Pad<H> {
    id: u64,
    app: H,
    window: H,
    input: H,
    display: H,
    buttons: HashMap<char, H>,
}

fn button(id: &str) -> Option<char> {
    Some(match id {
        "Zero" => '0',
        "One" => '1',
        "Two" => '2',
        "Three" => '3',
        "Four" => '4',
        "Five" => '5',
        "Six" => '6',
        "Seven" => '7',
        "Eight" => '8',
        "Nine" => '9',
        "Add" => '+',
        "Subtract" => '-',
        "Multiply" => '*',
        "Divide" => '/',
        "Equals" => '=',
        _ => return None,
    })
}

impl<P: AxProvider, C: AxClock> MacAxAdapter<P, C> {
    fn calc_front(&self, app: &P::Element, window: &P::Element, pid: i32) -> AxResult<()> {
        self.check_trusted()?;
        if self.front_app()? != *app
            || self.pid(app)? != pid
            || self.pid(window)? != pid
            || self.element(app, A::FocusedWindow)?.as_ref() != Some(window)
        {
            return Err(E::stale());
        }
        let g = self.guard(window)?;
        if g.protected || g.hidden || g.role != "AXWindow" {
            return Err(E::stale());
        }
        Ok(())
    }
    fn calc_bind(&self, s: &Step) -> Result<Pad<P::Element>> {
        let start = self.clock.now();
        self.valid_pid(s.pid)?;
        let app = self.front_app()?;
        if self.pid(&app)? != s.pid {
            return Err(CHANGED.into());
        }
        let window = self
            .element(&app, A::FocusedWindow)?
            .ok_or(E::NoFocusedWindow)?;
        self.calc_front(&app, &window, s.pid)?;
        let mut buttons = HashMap::new();
        let mut screen = None;
        let mut queue = VecDeque::from([(window.clone(), None, 0usize)]);
        let mut seen = HashSet::new();
        while let Some((node, mut input, depth)) = queue.pop_front() {
            self.deadline(start)?;
            if !seen.insert(node.clone())
                || self.pid(&node)? != s.pid
                || depth > self.limits.max_depth
            {
                return Err(CHANGED.into());
            }
            let g = self.guard(&node)?;
            if g.hidden || g.protected {
                continue;
            }
            match g.role.as_str() {
                "AXButton" => {
                    let id = self.batch(&node, &[A::Identifier])?.text(A::Identifier);
                    if let Some(k) = id.as_deref().and_then(button)
                        && s.keys.contains(k)
                    {
                        if buttons.contains_key(&k)
                            || !self.actions(&node)?.iter().any(|a| a == "AXPress")
                            || self.batch(&node, &[A::Enabled])?.flag(A::Enabled)? == Some(false)
                        {
                            return Err(CHANGED.into());
                        }
                        self.ancestry(&node, &window, s.pid)?;
                        buttons.insert(k, node);
                    }
                    continue;
                }
                "AXStaticText" => {
                    if let Some(root) = input
                        && screen.replace((root, node)).is_some()
                    {
                        return Err(UNVERIFIED.into());
                    }
                    continue;
                }
                "AXScrollArea" => {
                    if self
                        .batch(&node, &[A::Identifier])?
                        .text(A::Identifier)
                        .as_deref()
                        != Some("StandardInputView")
                    {
                        continue;
                    }
                    input = Some(node.clone());
                }
                "AXWindow" if node == window => (),
                "AXGroup" | "AXSplitGroup" | "AXLayoutArea" | "AXLayoutItem" => (),
                _ => continue,
            }
            let kids = self.children(&node, &g.role)?;
            if seen.len() + queue.len() + kids.len() > self.limits.max_nodes {
                return Err(UNVERIFIED.into());
            }
            queue.extend(kids.into_iter().map(|n| (n, input.clone(), depth + 1)));
        }
        self.deadline(start)?;
        if !s.keys.chars().all(|k| buttons.contains_key(&k)) {
            return Err(
                "I couldn't verify all the required Calculator buttons. No input sent.".into(),
            );
        }
        let (input, display) = screen.ok_or(UNVERIFIED)?;
        Ok(Pad {
            id: s.id,
            app,
            window,
            input,
            display,
            buttons,
        })
    }

    fn calc_attached(
        &self,
        node: &P::Element,
        p: &Pad<P::Element>,
        pid: i32,
    ) -> AxResult<Vec<P::Element>> {
        let path = self.ancestry(node, &p.window, pid)?;
        for pair in path.windows(2) {
            let g = self.guard(&pair[1])?;
            if g.protected || g.hidden || !self.children(&pair[1], &g.role)?.contains(&pair[0]) {
                return Err(E::stale());
            }
        }
        Ok(path)
    }

    fn calc_display(&self, p: &Pad<P::Element>, s: &Step) -> Result<Progress> {
        self.calc_front(&p.app, &p.window, s.pid)?;
        if !self.calc_attached(&p.display, p, s.pid)?.contains(&p.input)
            || self.guard(&p.input)?.role != "AXScrollArea"
            || self
                .batch(&p.input, &[A::Identifier])?
                .text(A::Identifier)
                .as_deref()
                != Some("StandardInputView")
        {
            return Err(CHANGED.into());
        }
        let g = self.guard(&p.display)?;
        if g.role != "AXStaticText" || g.protected || g.hidden {
            return Err(UNVERIFIED.into());
        }
        let value = match self.read(&p.display, A::Value)? {
            Some(V::String(v)) if !v.is_empty() => v,
            Some(V::Int(n)) => n.to_string(),
            Some(V::Float(f))
                if f.is_finite() && f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_992.0 =>
            {
                format!("{}", f as i64)
            }
            Some(V::String(_)) | None => self
                .batch(&p.display, &[A::Title])?
                .text(A::Title)
                .ok_or(UNVERIFIED)?,
            _ => return Err(UNVERIFIED.into()),
        };
        self.calc_front(&p.app, &p.window, s.pid)?;
        s.mac(&value)
    }

    pub(in crate::platform::ax) fn calculate(&mut self, s: &Step) -> Result<Progress> {
        self.check_trusted()?;
        let prior = self.calculator.take();
        let p = if s.bind {
            self.calc_bind(s)?
        } else {
            prior.filter(|p| p.id == s.id).ok_or(CHANGED)?
        };
        let progress = self.calc_display(&p, s)?;
        if progress == Progress::Sent {
            let key = s.key.ok_or(CHANGED)?;
            let node = p.buttons.get(&key).ok_or(CHANGED)?;
            self.calc_attached(node, &p, s.pid)?;
            let g = self.guard(node)?;
            if g.role != "AXButton" || g.hidden || g.protected {
                return Err(CHANGED.into());
            }
            let state = self.batch(node, &[A::Identifier, A::Enabled])?;
            if state.text(A::Identifier).as_deref().and_then(button) != Some(key)
                || state.flag(A::Enabled)? == Some(false)
                || !self.actions(node)?.iter().any(|a| a == "AXPress")
            {
                return Err(CHANGED.into());
            }
            // Probe again after the asynchronous app has answered the button queries.
            if self.calc_display(&p, s)? != Progress::Sent {
                return Err(CHANGED.into());
            }
            self.prepare(node)?;
            self.provider.perform_action(node, "AXPress").map_err(|e| {
                if e.proves_not_delivered() {
                    E::read("calculator button", e)
                } else {
                    uncertain("calculator button", e)
                }
            })?;
        }
        if s.bind || progress != Progress::Verified {
            self.calculator = Some(p)
        }
        Ok(progress)
    }
}
