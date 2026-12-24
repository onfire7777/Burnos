//! One main loop for a packaged app or a no-microphone rehearsal.
use crate::{
    Result,
    harness::{Card, Harness, Reply},
    orb::State,
    platform::{
        Gesture, Window,
        microphone::{Decision, Microphone},
    },
    speaker, store,
    ui::{Painter, overlay::Overlay},
    voice::{Event, Source, Voice},
};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
pub fn resources() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("BURNOS_MODELS") {
        return Ok(dir.into());
    }
    let bin = std::env::current_exe()?;
    let dir = bin.parent().ok_or("Unknown executable location")?;
    #[cfg(target_os = "macos")]
    if dir.ends_with("MacOS") {
        return Ok(dir
            .parent()
            .ok_or("Invalid bundle")?
            .join("Resources/models"));
    }
    Ok(dir.join("models"))
}
/// Exercise the protected OS field with synthetic input, without a profile,
/// microphone, model, key store or network request.
#[cfg(debug_assertions)]
pub fn check_key_prompt() -> Result<bool> {
    let window = Window::open(None)?;
    let key = window.provider_key(crate::cloud::Provider::OpenAI, true)?;
    Ok(key.is_some())
}

pub struct Launch {
    pub limit: Option<Duration>,
    pub wav: Option<PathBuf>,
}
struct App {
    voice: Voice,
    h: Harness,
    reply: Option<Reply>,
    overlay: Overlay,
    overlay_changed: bool,
    ui_dirty: bool,
    until: Instant,
    hold_result: Instant,
    refresh_output: Instant,
    recently_stopped: Instant,
    boot: Instant,
    active: Instant,
    loaded: bool,
    stream: bool,
    testing: bool,
    after_click: Option<(Instant, bool)>,
    menu_open: bool,
    greeted: bool,
    primed: bool,
    device_failed: bool,
    storage_stopped: bool,
    microphone: Microphone,
}
impl App {
    fn show(&mut self, r: Reply) {
        self.menu_open = false;
        let mode = self.h.profile().presentation;
        if !matches!(r.view, crate::harness::View::Grid(_)) {
            self.h.desktop.hide_grid();
        }
        self.overlay = Overlay::from_reply(&r, mode, &mut self.h.desktop);
        self.overlay_changed = true;
        self.ui_dirty = true;
        if !self.testing
            && !self.h.muted
            && !r.spoken.is_empty()
            && (mode != store::Presentation::Written || r.spoken == speaker::PREVIEW)
        {
            let preview = if r.card == Card::Voice && r.spoken == speaker::PREVIEW {
                self.h.preview_voice
            } else {
                None
            };
            self.voice
                .say(self.h.profile(), &r.spoken, preview, r.delivery)
        }
        let brief = matches!(r.view, crate::harness::View::Standard)
            && r.text.lines().count() <= 1
            && r.text.chars().count() <= 90;
        let seconds = match r.card {
            Card::Task if matches!(r.view, crate::harness::View::Question { .. }) => 61,
            Card::Approval if self.h.has_pending() => 31,
            Card::Settings if brief => (r.text.chars().count() / 12 + 4).clamp(5, 10),
            Card::Error if brief => 12,
            Card::Welcome
            | Card::Settings
            | Card::Models
            | Card::Project
            | Card::Cloud
            | Card::Error
            | Card::Microphone
            | Card::Credential => 30,
            Card::Terminal | Card::Task | Card::Note => 18,
            _ => (r.text.chars().count() / 12 + 3).clamp(4, 20),
        };
        let seconds = if matches!(r.view, crate::harness::View::Grid(_)) {
            25
        } else {
            seconds
        };
        let now = Instant::now();
        self.until = now + Duration::from_secs(seconds as u64);
        // Sequential completions must be readable even with silent playback.
        // Explicit user turns still replace the display immediately.
        self.hold_result = if matches!(r.view, crate::harness::View::Outcome { .. }) {
            now + Duration::from_secs((r.text.chars().count() as u64 / 24).clamp(3, 9))
        } else {
            now
        };
        self.reply = (!r.text.is_empty()).then_some(r);
    }
    fn welcome(&mut self) {
        if self.greeted || self.h.input_off {
            return;
        }
        self.greeted = true;
        if self.h.muted {
            self.show(Reply::silent(
                Card::Microphone,
                if self.h.profile().require_name {
                    format!(
                        "Muted. Say “{}, unmute” or click the orb.",
                        self.h.profile().wake.as_deref().unwrap_or("Hey BurnOS")
                    )
                } else {
                    "Muted. Say “unmute” or click the orb.".to_owned()
                },
            ));
            return;
        }
        let first = !self.h.profile().onboarded;
        if first {
            self.h.awaiting_setup = true;
            self.show(Reply {
                view: Default::default(),
                delivery: Default::default(),
                card: Card::Welcome,
                text: "You’re set up on this computer. Ask a question or tell me what you’d like to do.".into(),
                spoken: speaker::HELLO.into(),
            });
        } else if self.h.profile().require_name {
            let name = self.h.profile().wake.as_deref().unwrap_or("Hey BurnOS");
            self.show(Reply::silent(
                Card::Voice,
                format!("Start with “{name}”. Shift-click the orb for open conversation."),
            ));
        } else {
            self.show(Reply::silent(Card::Caption, "Ready"));
        }
    }
    fn stop(&mut self) {
        self.voice.stop();
        self.voice.discard();
        self.recently_stopped = Instant::now() + Duration::from_secs(2);
        self.h.hard_stop();
        self.reply = None;
        self.voice.configure(self.h.profile(), false, self.h.awake);
    }
    fn start_microphone(&mut self) {
        if self.testing || self.h.input_off || self.microphone.waiting() {
            return;
        }
        self.stream = false;
        self.greeted = false;
        self.microphone.request();
        self.check_access();
        if self.microphone.waiting() {
            eprintln!("Waiting for microphone permission");
            self.show(Reply::silent(Card::Microphone,
                "Choose Allow in the microphone prompt to use voice. Click the orb to keep the microphone off."));
        }
    }

    fn open_device(&mut self) {
        self.voice
            .configure(self.h.profile(), self.h.dictating, self.h.awake);
        self.voice
            .connect(Source::Mic(self.h.profile().device.clone()));
    }

    fn check_access(&mut self) {
        if self.h.input_off {
            self.microphone.cancel();
            return;
        }
        match self.microphone.poll() {
            Some(Decision::Allow) => {
                self.open_device();
                self.show(Reply::silent(Card::Voice, "Starting microphone…"));
            }
            Some(Decision::Deny) => self.access_denied(),
            None => {}
        }
    }

    fn access_denied(&mut self) {
        eprintln!("Microphone access unavailable");
        self.device_failed = false;
        self.stream = false;
        self.voice.close();
        let _ = self.h.close_input(false);
        #[cfg(target_os = "macos")]
        let help = "Enable BurnOS in System Settings → Privacy & Security → Microphone. Click the orb to retry.";
        #[cfg(windows)]
        let help = "Allow desktop apps in Settings → Privacy & security → Microphone. Click the orb to retry.";
        self.show(Reply::silent(Card::Microphone, help));
    }

    fn turn(&mut self, quiet: bool, receive: impl FnOnce(&mut Harness) -> Reply) {
        let (epoch, was, device) = (
            self.h.epoch,
            self.h.dictating,
            self.h.profile().device.clone(),
        );
        let r = receive(&mut self.h);
        if self.h.epoch != epoch {
            self.recently_stopped = Instant::now() + Duration::from_secs(2);
            self.voice.discard();
        }
        if self.testing {
            eprintln!("rehearsal {:?} | {}", r.card, r.text)
        }
        if self.h.input_off {
            self.voice.close();
            self.stream = false;
        }
        if device != self.h.profile().device && !self.testing && !self.h.input_off {
            self.start_microphone();
        }
        if !r.text.is_empty() || quiet {
            self.voice.stop();
            self.active = Instant::now();
            self.show(r);
        }
        if was != self.h.dictating {
            self.voice.discard()
        }
        self.voice
            .configure(self.h.profile(), self.h.dictating, self.h.awake);
    }
    fn provider_prompt(&mut self, window: &Window) {
        let Some(provider) = self.h.take_provider_prompt() else {
            return;
        };
        if self.testing || self.h.input_off || self.h.muted || !self.stream {
            return;
        }
        self.after_click = None;
        self.stream = false;
        let reply = if self.voice.suspend_for_key() {
            match window.provider_key(provider, false) {
                Ok(Some(key)) => self.h.connect_provider(provider, key),
                Ok(None) => Reply::new(Card::Credential, "Cancelled. No key was sent."),
                Err(e) => Reply::error(e),
            }
        } else {
            Reply::error("I couldn't pause the microphone. No key requested.")
        };
        self.active = Instant::now();
        self.voice.discard();
        self.open_device();
        self.show(reply)
    }
    fn gesture(&mut self, g: Gesture) {
        if self.h.store.requires_reopen() {
            if matches!(g, Gesture::Menu | Gesture::Quit) {
                self.h.quit = true;
            }
            return;
        }
        match g {
            Gesture::OpenConversation => {
                if !self.h.has_pending() && !self.h.dictating && !self.microphone.waiting() {
                    self.after_click = None;
                    self.voice.discard();
                    self.turn(true, |h| h.open_conversation().unwrap_or_else(Reply::error));
                }
            }
            Gesture::Click => {
                if self.microphone.waiting() {
                    self.microphone.cancel();
                    self.voice.close();
                    let r = match self.h.close_input(true) {
                        Ok(()) => Reply::silent(
                            Card::Microphone,
                            "Microphone off. Click the orb to restart.",
                        ),
                        Err(err) => Reply::error(err),
                    };
                    self.show(r);
                } else if self.h.input_off && !self.testing {
                    if let Err(e) = self.h.restore_input(self.device_failed) {
                        self.show(Reply::error(e));
                        return;
                    }
                    self.device_failed = false;
                    self.start_microphone();
                } else {
                    self.after_click = Some((Instant::now(), self.h.muted));
                    self.voice.stop();
                    self.voice.discard();
                    let r = self.h.toggle();
                    self.voice
                        .configure(self.h.profile(), self.h.dictating, self.h.awake);
                    self.show(r);
                }
            }
            Gesture::Double => {
                if let Some((stamp, before)) = self.after_click.take()
                    && stamp.elapsed() < Duration::from_secs(1)
                {
                    self.h.muted = before;
                    self.h.store.data.muted = before;
                }
                self.stop();
            }
            Gesture::Move(pos) => {
                self.h.store.data.location = Some(pos);
                if let Err(e) = self.h.store.save() {
                    self.show(Reply::error(e))
                }
            }
            Gesture::Menu => {
                if let Err(e) = self.h.dismiss_review() {
                    self.show(Reply::error(e));
                    return;
                }
                if self.menu_open && self.reply.is_some() {
                    self.h.quit = true
                } else {
                    let text = if self.h.profile().require_name {
                        "Shift-click the orb to turn off name-only mode. Double-click to stop. Right-click again to quit BurnOS."
                    } else {
                        "Click to mute. Double-click to stop. Drag to move. Right-click again to quit BurnOS."
                    };
                    self.show(Reply::silent(Card::Settings, text));
                    self.menu_open = true;
                }
            }
            Gesture::Dismiss => {
                self.voice.stop();
                self.menu_open = false;
                self.reply = None;
                self.overlay = Overlay::Hidden;
                self.overlay_changed = true;
                self.ui_dirty = true;
                self.h.dismiss_ui();
                if let Err(e) = self.h.dismiss_review() {
                    self.show(Reply::error(e))
                }
            }
            Gesture::Quit => self.h.quit = true,
        }
    }
    fn update(&mut self) {
        // A rename may already be visible when the directory flush fails.
        // Keep the error visible and keep the microphone closed until a
        // new process has loaded the actual committed profile.
        if self.h.store.requires_reopen() {
            if !self.storage_stopped {
                self.storage_stopped = true;
                self.microphone.cancel();
                self.stop();
                self.voice.close();
                self.h.input_off = true;
                self.stream = false;
                self.show(Reply::silent(
                    Card::Error,
                    format!("{} Right-click to quit.", store::REOPEN),
                ));
            }
            return;
        }
        if self.microphone.waiting() {
            self.check_access();
        }
        while let Some(event) = self.voice.poll() {
            match event {
                Event::Loaded(duration) => {
                    eprintln!("Loaded local speech model in {duration:.2?}");
                    self.loaded = true;
                    if self.stream {
                        self.welcome();
                    }
                }
                Event::Ready(_) => {
                    self.stream = true;
                    self.device_failed = false;
                    eprintln!("Input ready at {:.2?}", self.boot.elapsed());
                    if self.loaded {
                        self.welcome()
                    }
                }
                Event::Problem(message) => self.show(Reply::silent(Card::Error, message)),
                Event::StreamClosed(_, err) => {
                    if err.kind() == capta::ErrorKind::PermissionDenied {
                        self.access_denied();
                        continue;
                    }
                    if !self.h.input_off
                        && !self.testing
                        && self.microphone.retry_open(err.kind(), self.stream)
                    {
                        eprintln!("Retrying microphone startup");
                        self.open_device();
                        continue;
                    }
                    eprintln!("Microphone stopped ({:?})", err.kind());
                    self.device_failed = self.h.profile().device.is_some();
                    let _ = self.h.close_input(false);
                    self.stream = false;
                    self.voice.close();
                    let help = if self.device_failed {
                        "Click the orb to use the system microphone."
                    } else {
                        "Check your input device and click the orb to retry."
                    };
                    self.show(Reply::silent(
                        Card::Error,
                        format!("Microphone unavailable. {help} {err}"),
                    ))
                }
                Event::Heard {
                    line,
                    continuation,
                    started,
                    ended,
                    decode,
                    decision,
                    ..
                } => {
                    if self.testing {
                        eprintln!("Recognition {decode:.2?}")
                    }
                    let quiet = is_quiet_dismiss(&line, self.h.profile().wake.as_deref());
                    let clear_start = (!self.voice.input_pending()).then_some(started);
                    self.turn(quiet, |h| {
                        h.receive_transcript(
                            &line,
                            decision.as_deref(),
                            continuation,
                            ended,
                            clear_start,
                        )
                    })
                }
                Event::Interrupted { action, .. } => self.turn(true, |h| h.interrupt(action)),
                Event::AudioDrop => self.turn(true, Harness::input_gap),
                Event::RepeatHint { .. } => {
                    let allowed = !self.h.muted
                        && !self.h.input_off
                        && !self.h.has_pending()
                        && !self.h.dictating
                        && !self.h.profile().require_name
                        && (self.h.profile().wake.is_none() || self.h.awake);
                    if allowed {
                        self.turn(false, |_| {
                            Reply::new(Card::Voice, "I missed that. Please repeat.")
                        })
                    }
                }
            }
        }
        if !self.primed && !self.testing && self.loaded && self.stream && !self.h.muted {
            self.primed = true;
            let _ = self.h.warm_builtin_chat();
        }
        // With playback disabled leave a completed caption on screen so
        // even an immediate background result cannot replace it in one frame.
        let reading = (self.h.profile().volume == 0
            || self.h.profile().presentation == store::Presentation::Written)
            && self.until > Instant::now()
            && self
                .reply
                .as_ref()
                .is_some_and(|r| matches!(r.delivery, speaker::Delivery::Finish(..)));
        let now = Instant::now();
        let showing_result =
            self.reply.is_some() && (now < self.hold_result || now < self.recently_stopped);
        if let Some(r) = self
            .h
            .poll_voice(self.voice.occupied() || reading || showing_result)
        {
            self.show(r)
        }
        if Instant::now() >= self.refresh_output
            && let Some(reply) = self.reply.as_mut()
            && matches!(
                reply.view,
                crate::harness::View::Process { .. } | crate::harness::View::Tasks(_)
            )
        {
            self.refresh_output = Instant::now() + Duration::from_millis(250);
            let visible = if matches!(reply.view, crate::harness::View::Tasks(_)) {
                self.h.refresh_tasks(reply)
            } else {
                self.h.refresh_process(reply)
            };
            if !visible {
                self.reply = None;
            }
        }
        if self.voice.occupied() || self.h.busy() || self.h.has_pending() {
            self.active = Instant::now()
        }
        if self.active.elapsed() > Duration::from_secs(8)
            && !self.h.dictating
            && self.h.profile().wake.is_some()
            && self.h.awake
        {
            self.h.awake = false;
            self.voice.configure(self.h.profile(), false, false);
        }
        if Instant::now() >= self.until
            && !self.voice.occupied()
            && !self.h.has_pending()
            && (!self.microphone.waiting() || self.menu_open)
        {
            self.reply = None;
        }
    }
    fn state(&self) -> State {
        let speaking = self.voice.speaking();
        let muted = self.h.muted || self.h.input_off;
        let current = self.h.in_conversation();
        let mic = if speaking || muted || !self.h.awake {
            0.
        } else {
            if self.voice.listening() {
                (self.voice.mic().sqrt() * 2.6).clamp(0.03, 1.)
            } else {
                0.
            }
        };
        State {
            speaking,
            muted,
            waiting: !self.h.awake
                || (self.h.profile().require_name
                    && !self.h.dictating
                    && !self.h.expecting_request()),
            dictating: self.h.dictating,
            stopped: Instant::now() < self.recently_stopped,
            working: self.h.busy(),
            hosted: self.h.hosted_roles(),
            thinking: current
                || (self.voice.decoding()
                    && (!self.h.profile().require_name
                        || self.h.expecting_request()
                        || self.h.dictating)),
            preparing: !self.loaded || !self.stream && !muted,
            error: self.reply.as_ref().is_some_and(|r| r.card == Card::Error),
            mic,
            voice: (self.voice.output() * 2.).min(1.),
        }
    }
}
pub fn run(options: Launch) -> Result<()> {
    let boot = Instant::now();
    let assets = resources()?;
    let testing = options.limit.is_some();
    let home = if testing {
        std::env::temp_dir().join(format!(
            "burnos-rehearsal-{}-{}",
            std::process::id(),
            store::now()
        ))
    } else {
        store::home()
    };
    let workspace = if testing {
        None
    } else {
        std::env::var_os("BURNOS_WORKSPACE").map(PathBuf::from)
    };
    let desktop = crate::platform::desktop(testing);
    let mut h = Harness::open(
        &home,
        assets.join("qwen3.gguf"),
        workspace.as_deref(),
        desktop,
    )?;
    h.enable_early_speech();
    if let Some(dir) = std::env::current_exe()?.parent() {
        #[cfg(target_os = "macos")]
        let runtime = dir.parent().unwrap_or(dir).join("Resources/mnemosyne");
        #[cfg(windows)]
        let runtime = dir.join("mnemosyne");
        if runtime.is_dir() {
            h.attach_memory(runtime);
        }
    }
    let mut window = Window::open(h.profile().location)?;
    let voice = Voice::start(assets, h.profile(), !testing);
    h.voice_health = voice.health();
    if !testing {
        h.index_applications();
    }
    let mut painter = Painter::new()?;
    let mut app = App {
        h,
        voice,
        reply: None,
        overlay: Overlay::Hidden,
        overlay_changed: false,
        ui_dirty: false,
        until: boot,
        hold_result: boot,
        refresh_output: boot,
        recently_stopped: boot,
        active: boot,
        boot,
        loaded: false,
        stream: false,
        testing,
        after_click: None,
        menu_open: false,
        greeted: false,
        primed: false,
        device_failed: false,
        storage_stopped: false,
        microphone: Microphone::default(),
    };
    app.show(Reply::silent(Card::Welcome, "Starting local voice…"));
    let mut last = boot;
    let mut first = true;
    let mut next = boot;
    let mut heard = false;
    loop {
        if options.limit.is_some_and(|t| boot.elapsed() >= t) || app.h.quit {
            break;
        }
        app.update();
        if !app.h.store.requires_reopen() {
            app.provider_prompt(&window);
        }
        if app.ui_dirty {
            app.ui_dirty = false;
            next = Instant::now();
        }
        let now = Instant::now();
        if app.testing && app.h.has_readback() {
            heard = true
        }
        if now >= next {
            let state = app.state();
            let stale_overlay = app.overlay.stale(|pid| window.in_front(pid));
            if (app.reply.is_none() && !matches!(app.overlay, Overlay::Hidden)) || stale_overlay {
                app.h.desktop.hide_grid();
                app.overlay = Overlay::Hidden;
                app.overlay_changed = true;
                if stale_overlay
                    && app.reply.as_ref().is_some_and(|r| {
                        matches!(
                            r.view,
                            crate::harness::View::Grid(_) | crate::harness::View::Controls(_)
                        )
                    })
                {
                    app.h.desktop.dismiss_controls();
                    app.reply = None;
                }
            }
            if app.overlay_changed {
                app.overlay_changed = false;
                if let Err(err) = window.present_overlay(&app.overlay, &painter) {
                    eprintln!("Returning to the orb. Overlay unavailable. {err}");
                    app.h.desktop.hide_grid();
                    app.overlay = Overlay::Hidden;
                    let _ = window.present_overlay(&app.overlay, &painter);
                }
            }
            let p = app.h.profile();
            let frame = painter.compose(
                state,
                now.duration_since(last).as_secs_f32(),
                window.scale(),
                p,
                app.reply
                    .as_ref()
                    .filter(|_| !matches!(app.overlay, Overlay::Caption(_))),
            );
            window.render(frame, p.topmost, p.size)?;
            if first {
                first = false;
                eprintln!("First frame {:.2?}", boot.elapsed());
                if let Some(path) = &options.wav {
                    app.voice.connect(Source::Recording(path.clone()))
                } else if app.h.input_off {
                    app.show(Reply::silent(
                        Card::Microphone,
                        "Microphone off. Click the orb to restart.",
                    ));
                } else if !testing {
                    app.start_microphone()
                } else {
                    app.stream = true
                }
            }
            last = now;
            let interval = if state.working || state.mic > 0.01 || state.speaking || state.stopped {
                16
            } else {
                50
            };
            next = now + Duration::from_millis(interval);
        }
        if let Some(g) = window.poll(
            next.saturating_duration_since(Instant::now())
                .min(Duration::from_millis(20)),
        ) {
            app.gesture(g);
            next = Instant::now();
        }
    }
    app.stop();
    if testing {
        let loaded = app.loaded;
        drop(app);
        std::fs::remove_dir_all(home)?;
        if !loaded || (options.wav.is_some() && !heard) {
            return Err("Voice rehearsal incomplete".into());
        }
    }
    Ok(())
}

pub(crate) fn is_quiet_dismiss(line: &str, wake: Option<&str>) -> bool {
    let norm = crate::tools::normal(line);
    let control = crate::commands::address(&norm, wake).unwrap_or(&norm);
    matches!(
        crate::commands::polite(control),
        "stop talking"
            | "stop speaking"
            | "be quiet"
            | "dismiss"
            | "hide that"
            | "close that"
            | "hide it"
            | "close settings"
            | "clear highlights"
            | "hide numbers"
            | "clear the screen labels"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h6_quiet_dismiss_handles_wake_and_polite_prefixes() {
        for phrase in [
            "Hide that",
            "Hey BurnOS, hide that.",
            "BurnOS, close settings",
            "Burn-OS, dismiss!",
            "Please close settings.",
            "Can you hide that?",
            "Hey BurnOS, stop talking.",
            "BurnOS, clear highlights",
            "Close that please",
            "Hide it",
        ] {
            assert!(
                is_quiet_dismiss(phrase, None),
                "expected quiet dismiss match for {phrase:?}"
            );
        }
        assert!(is_quiet_dismiss("Computer, close settings", Some("computer")));
        assert!(!is_quiet_dismiss("Open settings", None));
        assert!(!is_quiet_dismiss("BurnOS, what time is it?", None));
    }
}
