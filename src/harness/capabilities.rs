//! Wave 2 capability bridges wired into Harness: Voice Board of Directors,
//! Multiple Voice Agent Teams, Paperclip Coordination, Messaging Gateways,
//! Scheduled Jobs, Updater & Local Models, X Search, Video Analysis,
//! explicit OS clipboard actions, and deep computer-use key-chord fallback.

use super::*;
use crate::adapters::{
    core::{AdapterError, CancelToken, ProgressSink, TimeoutBudget},
    video::{self, VideoAdapter, VideoAnalyzeOptions, VideoVoiceCommand},
    x_search::{
        self, EnvXCredentialStore, XCommandOutput, XHttpClient, XHttpResponse, XSearchAdapter,
        XSearchQuery, XVoiceCommand,
    },
};
use crate::board::{self, BoardCommand, BoardRoom};
use crate::desktop::deep_use;
use crate::gateways::{self, GatewayCommand, GatewayHub, Platform as GatewayPlatform};
use crate::paperclip::{self, Coordinator as PaperclipCoordinator, PaperclipCommand};
use crate::platform::clipboard as os_clipboard;
use crate::scheduler::{self, Scheduler, VoiceCommand as ScheduleVoiceCommand};
use crate::teams::{self, TeamCommand, TeamManager};
use crate::updater::{
    self, LocalModelRegistry, LocalModelVoiceCommand, ReleaseChannel, UpdateVoiceCommand, Updater,
    VoiceCommand as UpdaterVoiceCommand,
};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Default)]
struct OfflineXHttpClient;

impl XHttpClient for OfflineXHttpClient {
    fn get_json(
        &self,
        url: &str,
        _bearer_token: Option<&str>,
        _budget: &TimeoutBudget,
        cancel: &CancelToken,
        _progress: Option<&dyn ProgressSink>,
    ) -> std::result::Result<XHttpResponse, AdapterError> {
        cancel.check()?;
        let _ = x_search::validate_x_api_url(url)?;
        Err(AdapterError::Transport {
            message: "X search is offline right now. Connect a live transport or open x.com in your browser.".into(),
        })
    }
}

fn adapter_error_text(err: &AdapterError) -> String {
    match err {
        AdapterError::Cancelled => "Cancelled.".into(),
        AdapterError::Timeout { stage, .. } => format!("Timed out during {stage}."),
        AdapterError::SchemaViolation { reason, .. } => reason.clone(),
        AdapterError::PolicyDenied { reason } => reason.clone(),
        AdapterError::ScopeDenied { required, .. } => {
            format!("This action requires {required} permission.")
        }
        AdapterError::AccountAmbiguous { service, .. } => {
            format!("Multiple {service} accounts matched. Specify which one.")
        }
        AdapterError::AuthRequired { service, .. } => {
            format!("{service} authentication is required first.")
        }
        AdapterError::GrantRevoked { service, .. } => {
            format!("Access to {service} was revoked.")
        }
        AdapterError::Transport { message } => message.clone(),
        other => format!("{other:?}"),
    }
}

fn format_x_output(output: &XCommandOutput) -> String {
    match output {
        XCommandOutput::Search(resp) => {
            x_search::summarize_posts_for_voice(&resp.compiled_query, &resp.posts, false).headline
        }
        XCommandOutput::Post(post) => x_search::summarize_post_for_voice(post, false).headline,
        XCommandOutput::Thread(thread) => {
            x_search::summarize_thread_for_voice(thread, false).headline
        }
        XCommandOutput::Profile(profile) => {
            x_search::summarize_profile_for_voice(profile, false).headline
        }
    }
}

pub(super) fn is_gateway_send(cmd: &GatewayCommand) -> bool {
    matches!(cmd, GatewayCommand::Send { .. })
}

pub(super) fn is_updater_high_risk(cmd: &UpdaterVoiceCommand) -> bool {
    matches!(
        cmd,
        UpdaterVoiceCommand::Update(
            UpdateVoiceCommand::InstallUpdate | UpdateVoiceCommand::RollbackUpdate
        )
    )
}

pub(super) fn parse_deep_key_chord(plain: &str) -> Option<crate::desktop::Command> {
    let explicit_key_intent = plain.starts_with("press ")
        || plain.starts_with("hit ")
        || plain.starts_with("tap ")
        || plain.split_whitespace().any(|w| {
            matches!(
                w,
                "command" | "cmd" | "control" | "ctrl" | "alt" | "option" | "shift"
            )
        });
    if !explicit_key_intent {
        return None;
    }
    let platform = deep_use::Platform::current();
    let chord = deep_use::parse_key_chord(plain, platform)?;
    use crate::desktop::{Command, Shortcut};
    use deep_use::{Key, Modifier};

    let primary = platform.primary_modifier();
    let has_primary = chord.modifiers.contains(&primary);
    let has_shift = chord.modifiers.contains(&Modifier::Shift);
    let has_ctrl = chord.modifiers.contains(&Modifier::Control);
    let has_alt = chord.modifiers.contains(&Modifier::Alt);

    if has_primary && chord.modifiers.len() == 1 {
        return match chord.key {
            Key::Char('z') => Some(Command::Shortcut(Shortcut::Undo)),
            Key::Char('t') => Some(Command::Shortcut(Shortcut::NewTab)),
            Key::Char('f') => Some(Command::Shortcut(Shortcut::Find)),
            Key::Char('r') => Some(Command::Shortcut(Shortcut::Reload)),
            Key::Char('=') => Some(Command::Zoom(true)),
            Key::Char('-') => Some(Command::Zoom(false)),
            Key::Char('[') => Some(Command::Shortcut(Shortcut::Back)),
            Key::Char(']') => Some(Command::Shortcut(Shortcut::Forward)),
            _ => None,
        };
    }
    if has_ctrl && chord.key == Key::Tab {
        return Some(Command::SwitchTab(!has_shift));
    }
    if has_alt && chord.modifiers.len() == 1 {
        return match chord.key {
            Key::Left => Some(Command::Shortcut(Shortcut::Back)),
            Key::Right => Some(Command::Shortcut(Shortcut::Forward)),
            _ => None,
        };
    }
    if chord.modifiers.is_empty() {
        let name = match chord.key {
            Key::Enter => "enter",
            Key::Tab => "tab",
            Key::Escape => "escape",
            Key::Space => "space",
            Key::Backspace => "backspace",
            Key::Delete => "delete",
            Key::Up => "up",
            Key::Down => "down",
            Key::Left => "left",
            Key::Right => "right",
            Key::Home => "home",
            Key::End => "end",
            Key::PageUp => "page up",
            Key::PageDown => "page down",
            _ => return None,
        };
        return Some(Command::Press(name.to_owned()));
    }
    None
}

impl Harness {
    pub(super) fn maybe_open_persisted_capabilities(&mut self) {
        if self.store.dir.join("board_directors.json").exists() {
            self.board_room = BoardRoom::open(&self.store.dir).ok();
        }
        if self.store.dir.join("teams.json").exists() {
            self.team_manager = TeamManager::open(&self.store.dir).ok();
        }
        if self.store.dir.join("paperclip_state.json").exists() {
            self.paperclip = PaperclipCoordinator::open(&self.store.dir).ok();
        }
        if self.store.dir.join("gateways.json").exists() {
            self.gateway_hub = GatewayHub::live(&self.store.dir).ok();
        }
        if self.store.dir.join("schedules.json").exists() {
            self.scheduler = Scheduler::open(&self.store.dir).ok();
        }
        let models_path = self.store.dir.join("local_models.json");
        if models_path.exists() {
            self.local_models = LocalModelRegistry::load_from_file(&models_path).ok();
        }
    }

    fn board_room_mut(&mut self) -> Result<&mut BoardRoom> {
        if self.board_room.is_none() {
            self.board_room = Some(BoardRoom::open(&self.store.dir)?);
        }
        self.board_room
            .as_mut()
            .ok_or_else(|| "Board room is unavailable.".into())
    }

    fn team_manager_mut(&mut self) -> Result<&mut TeamManager> {
        if self.team_manager.is_none() {
            self.team_manager = Some(TeamManager::open(&self.store.dir)?);
        }
        self.team_manager
            .as_mut()
            .ok_or_else(|| "Voice agent teams are unavailable.".into())
    }

    fn paperclip_mut(&mut self) -> Result<&mut PaperclipCoordinator> {
        if self.paperclip.is_none() {
            self.paperclip = Some(
                PaperclipCoordinator::open(&self.store.dir)
                    .map_err(|e| format!("Paperclip coordinator error: {e}"))?,
            );
        }
        self.paperclip
            .as_mut()
            .ok_or_else(|| "Paperclip coordinator is unavailable.".into())
    }

    fn gateway_hub_mut(&mut self) -> Result<&mut GatewayHub> {
        if self.gateway_hub.is_none() {
            self.gateway_hub = Some(
                GatewayHub::live(&self.store.dir)
                    .map_err(|e| format!("Messaging gateways unavailable: {e}"))?,
            );
        }
        self.gateway_hub
            .as_mut()
            .ok_or_else(|| "Messaging gateways are unavailable.".into())
    }

    fn scheduler_mut(&mut self) -> Result<&mut Scheduler> {
        if self.scheduler.is_none() {
            self.scheduler = Some(
                Scheduler::open(&self.store.dir)
                    .map_err(|e| format!("Scheduler unavailable: {e}"))?,
            );
        }
        self.scheduler
            .as_mut()
            .ok_or_else(|| "Scheduler is unavailable.".into())
    }

    fn updater_mut(&mut self) -> &mut Updater {
        if self.updater.is_none() {
            self.updater = Some(Updater::for_current_build(self.store.dir.join("updates")));
        }
        self.updater.as_mut().expect("updater initialized")
    }

    fn local_models_mut(&mut self) -> &mut LocalModelRegistry {
        if self.local_models.is_none() {
            let path = self.store.dir.join("local_models.json");
            let reg = LocalModelRegistry::load_from_file(&path)
                .unwrap_or_else(|_| LocalModelRegistry::new());
            self.local_models = Some(reg);
        }
        self.local_models
            .as_mut()
            .expect("local model registry initialized")
    }

    fn save_local_models(&self) {
        if let Some(reg) = self.local_models.as_ref() {
            let path = self.store.dir.join("local_models.json");
            let _ = reg.save_to_file(&path);
        }
    }

    pub(super) fn on_user_speech_interrupt_capabilities(&mut self, cancel_queue: bool) {
        if let Some(mgr) = self.team_manager.as_mut() {
            if cancel_queue {
                let _ = mgr.on_user_cancel(true);
            } else {
                let _ = mgr.on_user_speech_start();
            }
        }
    }

    pub(super) fn poll_capabilities(&mut self, occupied: bool) -> Option<Reply> {
        if self.muted
            || self.dictating
            || !self.awake
            || self.input_off
            || self.has_pending()
            || occupied
        {
            return None;
        }
        if let Some(mgr) = self.team_manager.as_mut()
            && let Some(grant) = mgr.poll_floor()
        {
            let text = grant.attributed_text.clone();
            let _ = mgr.finish_speaking(grant.request_id);
            return Some(Reply::new(Card::Task, clip(&text, 330)));
        }
        if let Some(sched) = self.scheduler.as_mut() {
            let due = sched.poll_due(now_epoch_secs());
            if let Some(first) = due.first() {
                let extra = if due.len() > 1 {
                    format!(" ({} more due)", due.len() - 1)
                } else {
                    String::new()
                };
                let label = if first.job_name.trim().is_empty() {
                    format!("Scheduled job {}", first.job_id)
                } else {
                    first.job_name.clone()
                };
                let msg = format!(
                    "Scheduled job {label} is due: {}{extra}",
                    clip(&first.prompt, 140)
                );
                return Some(Reply::new(Card::Task, msg));
            }
        }
        None
    }

    // --- Direct Voice Command Routers ---

    pub(super) fn board_voice_command(&mut self, raw: &str) -> Result<Option<Reply>> {
        let cmd = if let Some(room) = self.board_room.as_ref() {
            board::parse_voice_command_with_context(raw, room.roster(), room.has_live_session())
        } else {
            board::parse_voice_command_with_context(raw, &[], false)
        };
        let Some(cmd) = cmd else {
            return Ok(None);
        };
        self.perform_board(cmd).map(Some)
    }

    pub(super) fn teams_voice_command(&mut self, raw: &str) -> Result<Option<Reply>> {
        let Some(cmd) = teams::parse_voice_command(raw) else {
            return Ok(None);
        };
        self.perform_voice_team(cmd).map(Some)
    }

    pub(super) fn paperclip_priority_voice_command(&mut self, raw: &str) -> Result<Option<Reply>> {
        let Some(cmd) = paperclip::parse_voice_command(raw) else {
            return Ok(None);
        };
        let priority = matches!(
            cmd,
            PaperclipCommand::Overview
                | PaperclipCommand::CreateAgent { .. }
                | PaperclipCommand::BudgetStatus { .. }
                | PaperclipCommand::SetBudget { .. }
                | PaperclipCommand::RaiseBudget { .. }
                | PaperclipCommand::ReclaimLeases
                | PaperclipCommand::AddDependency { .. }
                | PaperclipCommand::RemoveDependency { .. }
                | PaperclipCommand::CheckoutTask { .. }
                | PaperclipCommand::HeartbeatLease { .. }
        );
        if !priority {
            return Ok(None);
        }
        self.perform_paperclip(cmd).map(Some)
    }

    pub(super) fn paperclip_voice_command(&mut self, raw: &str) -> Result<Option<Reply>> {
        let Some(cmd) = paperclip::parse_voice_command(raw) else {
            return Ok(None);
        };
        self.perform_paperclip(cmd).map(Some)
    }

    pub(super) fn gateway_voice_command(&mut self, raw: &str) -> Result<Option<Reply>> {
        let Some(cmd) = gateways::parse_voice_command(raw) else {
            return Ok(None);
        };
        if let GatewayCommand::Send {
            platform,
            ref target,
            ref text,
        } = cmd
        {
            if sensitive(text) || self.providers.contains_key(text) {
                return Ok(Some(Reply::new(
                    Card::Credential,
                    "Please keep credentials out of outbound messages.",
                )));
            }
            let summary = format!(
                "Send a {platform} message to {} saying “{}”?",
                clip(target, 48),
                clip(text, 96)
            );
            return Ok(Some(self.review(Action::Gateway(cmd), summary)));
        }
        self.perform_gateway(cmd).map(Some)
    }

    pub(super) fn scheduler_voice_command(&mut self, raw: &str) -> Result<Option<Reply>> {
        let now = now_epoch_secs();
        let Some(cmd) = scheduler::parse_voice_command(raw, now) else {
            return Ok(None);
        };
        self.perform_schedule(cmd).map(Some)
    }

    pub(super) fn updater_voice_command(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let Some(cmd) = updater::parse_voice_command(raw) else {
            return Ok(None);
        };
        // Never hijack bare undo/redo/switch back unless local model configs actually have undo history.
        let plain = commands::polite(line);
        if matches!(
            cmd,
            UpdaterVoiceCommand::LocalModel(
                LocalModelVoiceCommand::Undo | LocalModelVoiceCommand::Redo
            )
        ) && !plain.contains("model")
        {
            let has_local_model_history = self
                .local_models
                .as_ref()
                .is_some_and(|reg| reg.can_undo());
            if !has_local_model_history {
                return Ok(None);
            }
        }
        if is_updater_high_risk(&cmd) {
            let summary = match &cmd {
                UpdaterVoiceCommand::Update(UpdateVoiceCommand::InstallUpdate) => {
                    "Install the staged BurnOS update?".to_owned()
                }
                UpdaterVoiceCommand::Update(UpdateVoiceCommand::RollbackUpdate) => {
                    "Roll back BurnOS to the previous version?".to_owned()
                }
                _ => "Apply BurnOS update action?".to_owned(),
            };
            return Ok(Some(self.review(Action::Updater(cmd), summary)));
        }
        self.perform_updater(cmd).map(Some)
    }

    pub(super) fn x_search_voice_command(&mut self, raw: &str) -> Result<Option<Reply>> {
        let Some(cmd) = x_search::parse_voice_command(raw) else {
            return Ok(None);
        };
        self.perform_x_search(cmd).map(Some)
    }

    pub(super) fn video_voice_command(&mut self, raw: &str) -> Result<Option<Reply>> {
        let Some(cmd) = video::parse_voice_command(raw) else {
            return Ok(None);
        };
        self.perform_video(cmd).map(Some)
    }

    pub(super) fn explicit_clipboard_command(&mut self, line: &str) -> Option<Reply> {
        let asked = commands::polite(line);
        if matches!(
            asked,
            "clear clipboard history" | "clear my clipboard history" | "erase clipboard history"
        ) {
            self.clipboard_history = crate::clipboard_history::History::new(
                crate::clipboard_history::Limits::default(),
            )
            .unwrap_or_default();
            return Some(Reply::new(Card::Voice, "Cleared session clipboard history."));
        }
        if matches!(
            asked,
            "copy that"
                | "copy the last answer"
                | "copy last answer"
                | "copy that to my clipboard"
                | "copy to clipboard"
                | "copy to my clipboard"
        ) {
            let candidate = self
                .last_spoken_answer
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    self.profile()
                        .history
                        .last()
                        .map(|d| d.answer.clone())
                        .filter(|s| !s.trim().is_empty())
                });
            let Some(text) = candidate else {
                return Some(Reply::new(Card::Voice, "There's nothing to copy yet."));
            };
            if sensitive(&text) || self.providers.contains_key(&text) {
                return Some(Reply::new(
                    Card::Credential,
                    "I won't copy sensitive details to the clipboard.",
                ));
            }
            if os_clipboard::write_text(&text).is_err() {
                return Some(Reply::new(
                    Card::Error,
                    "I couldn't write to the system clipboard.",
                ));
            }
            let now_ms = self.clipboard_started.elapsed().as_millis() as u64;
            let _ = self.clipboard_history.capture(
                now_ms,
                crate::clipboard_history::Policy::LocalOnly,
                || vec![crate::clipboard_history::Format::Text(text.clone())],
            );
            return Some(Reply::new(Card::Voice, "Copied to your clipboard."));
        }
        if matches!(
            asked,
            "read my clipboard"
                | "read the clipboard"
                | "read clipboard"
                | "whats in my clipboard"
                | "what is in my clipboard"
                | "whats on my clipboard"
                | "what is on my clipboard"
                | "read what is in my clipboard"
                | "read what is in my clipboard right now"
                | "read whats in my clipboard"
                | "read whats on my clipboard"
                | "show my clipboard"
        ) {
            let now_ms = self.clipboard_started.elapsed().as_millis() as u64;
            return Some(match os_clipboard::read_system() {
                Ok(os_clipboard::Snapshot::Protected) => {
                    let _ = self.clipboard_history.capture(
                        now_ms,
                        crate::clipboard_history::Policy::Protected,
                        Vec::new,
                    );
                    Reply::new(Card::Voice, "That clipboard item is private.")
                }
                Ok(os_clipboard::Snapshot::Empty) => {
                    Reply::new(Card::Voice, "Your clipboard is empty.")
                }
                Ok(os_clipboard::Snapshot::Text(text)) => {
                    if sensitive(&text) || self.providers.contains_key(&text) {
                        let _ = self.clipboard_history.capture(
                            now_ms,
                            crate::clipboard_history::Policy::Protected,
                            Vec::new,
                        );
                        Reply::new(Card::Credential, "That clipboard item looks sensitive, so I hid it.")
                    } else {
                        let preview = clip(text.trim(), 220);
                        let _ = self.clipboard_history.capture(
                            now_ms,
                            crate::clipboard_history::Policy::LocalOnly,
                            || vec![crate::clipboard_history::Format::Text(text)],
                        );
                        Reply::new(Card::Voice, preview)
                    }
                }
                Ok(os_clipboard::Snapshot::Png(png)) => {
                    let bytes = png.len();
                    let _ = self.clipboard_history.capture(
                        now_ms,
                        crate::clipboard_history::Policy::LocalOnly,
                        || vec![crate::clipboard_history::Format::Png(png)],
                    );
                    Reply::new(
                        Card::Voice,
                        format!("Your clipboard holds a PNG image ({bytes} bytes)."),
                    )
                }
                Err(_) => Reply::new(Card::Error, "I couldn't read the system clipboard."),
            });
        }
        None
    }

    // --- Action Executors (Shared by Direct Voice & AI Tools) ---

    pub(super) fn perform_board(&mut self, cmd: BoardCommand) -> Result<Reply> {
        let room = self.board_room_mut()?;
        let reply = room.handle_command_offline(cmd)?;
        let script = reply.spoken_script();
        let text = if script.trim().is_empty() {
            "Board updated.".to_owned()
        } else {
            script
        };
        Ok(Reply::new(Card::Voice, text))
    }

    pub(super) fn perform_voice_team(&mut self, cmd: TeamCommand) -> Result<Reply> {
        let mgr = self.team_manager_mut()?;
        let reply = mgr.execute(cmd)?;
        Ok(Reply::new(Card::Task, reply.spoken))
    }

    pub(super) fn perform_paperclip(&mut self, cmd: PaperclipCommand) -> Result<Reply> {
        let coord = self.paperclip_mut()?;
        let reply = coord.execute(cmd, paperclip::current_epoch_secs());
        if reply.ok {
            Ok(Reply::new(Card::Task, reply.spoken))
        } else {
            Ok(Reply::new(Card::Error, reply.spoken))
        }
    }

    pub(super) fn perform_gateway(&mut self, cmd: GatewayCommand) -> Result<Reply> {
        let hub = self.gateway_hub_mut()?;
        let cancel = Cancel::default();
        match hub.execute_command(cmd, &cancel) {
            Ok(reply) => Ok(Reply::new(Card::Voice, reply.spoken)),
            Err(err) => Ok(Reply::new(Card::Error, err.to_string())),
        }
    }

    pub(super) fn perform_schedule(&mut self, cmd: ScheduleVoiceCommand) -> Result<Reply> {
        let sched = self.scheduler_mut()?;
        match sched.execute_voice_command(cmd, now_epoch_secs()) {
            Ok(res) => Ok(Reply::new(Card::Task, res.spoken)),
            Err(err) => Ok(Reply::new(Card::Error, err.to_string())),
        }
    }

    pub(super) fn perform_updater(&mut self, cmd: UpdaterVoiceCommand) -> Result<Reply> {
        match cmd {
            UpdaterVoiceCommand::Update(ucmd) => {
                let updater = self.updater_mut();
                let msg = match ucmd {
                    UpdateVoiceCommand::ShowVersion => {
                        let policy = updater.policy();
                        let mode = if policy.network_opt_in && policy.auto_check {
                            "automatic checks enabled"
                        } else if policy.network_opt_in {
                            "manual network checks enabled"
                        } else {
                            "offline-first (network checks off)"
                        };
                        format!(
                            "{}. Channel: {}. Updates are {mode}.",
                            updater.installed().summary(),
                            policy.channel.as_str()
                        )
                    }
                    UpdateVoiceCommand::CheckForUpdates => {
                        match updater.check_now(&updater::OfflineTransport) {
                            Ok(updater::CheckOutcome::OfflineSkipped) => {
                                "Automatic update checks are offline by default. Say enable automatic updates or stage a local update file.".into()
                            }
                            Ok(updater::CheckOutcome::Checked { comparison, .. }) => {
                                format!("Update check complete: {comparison:?}.")
                            }
                            Err(_) => {
                                format!(
                                    "Offline update check: running {}. No network update server is attached.",
                                    updater.installed().summary()
                                )
                            }
                        }
                    }
                    UpdateVoiceCommand::InstallUpdate => {
                        if let Some(staged) = updater.staged().cloned() {
                            format!(
                                "Staged update {} is verified and ready to swap.",
                                staged.version
                            )
                        } else {
                            "No update is staged yet. Check for or stage an update first.".into()
                        }
                    }
                    UpdateVoiceCommand::RollbackUpdate => match updater.load_plan() {
                        Ok(Some(mut plan)) => match updater.rollback(&mut plan) {
                            Ok(receipt) => format!(
                                "Rolled back BurnOS to {}.",
                                receipt.restored_version
                            ),
                            Err(err) => format!("Rollback could not run: {err}"),
                        },
                        Ok(None) => "There is no applied update to roll back.".into(),
                        Err(err) => format!("Could not read update rollback state: {err}"),
                    },
                    UpdateVoiceCommand::SetAutoUpdate { enabled } => {
                        updater.set_network_opt_in(enabled);
                        updater.set_auto_check(enabled);
                        if enabled {
                            "Automatic update checks enabled.".into()
                        } else {
                            "Automatic update checks disabled. BurnOS stays offline-first.".into()
                        }
                    }
                    UpdateVoiceCommand::SetChannel { channel } => {
                        updater.set_channel(channel);
                        format!("Update channel set to {}.", channel.as_str())
                    }
                };
                Ok(Reply::new(Card::Voice, msg))
            }
            UpdaterVoiceCommand::LocalModel(lcmd) => {
                let reg = self.local_models_mut();
                match updater::execute_local_model_command(reg, &lcmd) {
                    Ok(msg) => {
                        self.save_local_models();
                        Ok(Reply::new(Card::Models, msg))
                    }
                    Err(err) => Ok(Reply::new(Card::Error, err.to_string())),
                }
            }
        }
    }

    pub(super) fn perform_x_search(&mut self, cmd: XVoiceCommand) -> Result<Reply> {
        let adapter = XSearchAdapter::new(
            Arc::new(OfflineXHttpClient),
            Arc::new(EnvXCredentialStore::system()),
        );
        let cancel = CancelToken::standalone();
        match adapter.execute_voice_command(cmd, &cancel, None) {
            Ok(result) => Ok(Reply::new(Card::Voice, format_x_output(&result.data))),
            Err(err) => Ok(Reply::new(Card::Voice, adapter_error_text(&err))),
        }
    }

    pub(super) fn perform_video(&mut self, cmd: VideoVoiceCommand) -> Result<Reply> {
        let adapter = VideoAdapter::offline();
        let cancel = CancelToken::standalone();
        match cmd {
            VideoVoiceCommand::AnalyzeLocalFile {
                file_path,
                focus_question,
            } => {
                let cwd = self.cwd();
                let base = cwd.strip_prefix(&self.workspace).unwrap_or(Path::new(""));
                let rel = base.join(&file_path);
                let resolved = tools::resolve(&self.workspace, &rel)
                    .map_err(|_| "That video file couldn't be opened inside this workspace.")?;
                let result = adapter
                    .analyze_local_file(
                        &resolved,
                        VideoAnalyzeOptions::default(),
                        &cancel,
                        None,
                    )
                    .map_err(|e| adapter_error_text(&e))?;
                let summary = VideoAdapter::summarize_for_voice(&result.data);
                let spoken = if let Some(q) = focus_question.as_deref() {
                    VideoAdapter::answer_question(&result.data, q)
                        .ok()
                        .map(|a| a.answer)
                        .unwrap_or(summary.headline)
                } else {
                    summary.headline
                };
                self.last_video_analysis = Some(result.data);
                Ok(Reply::new(Card::Voice, spoken))
            }
            VideoVoiceCommand::AnalyzeUrl { url, .. } => {
                match adapter.analyze_url(&url, VideoAnalyzeOptions::default(), &cancel, None) {
                    Ok(result) => {
                        let summary = VideoAdapter::summarize_for_voice(&result.data);
                        self.last_video_analysis = Some(result.data);
                        Ok(Reply::new(Card::Voice, summary.headline))
                    }
                    Err(err) => Ok(Reply::new(Card::Voice, adapter_error_text(&err))),
                }
            }
            VideoVoiceCommand::AskAboutVideo { question, .. } => {
                if let Some(analysis) = self.last_video_analysis.as_ref() {
                    match VideoAdapter::answer_question(analysis, &question) {
                        Ok(answer) => Ok(Reply::new(Card::Voice, answer.answer)),
                        Err(_) => Ok(Reply::new(
                            Card::Voice,
                            "I didn't find a matching moment in that video transcript.",
                        )),
                    }
                } else {
                    Ok(Reply::new(
                        Card::Voice,
                        "Analyze a local or remote video first before asking about it.",
                    ))
                }
            }
            VideoVoiceCommand::ListChapters { .. } => {
                if let Some(analysis) = self.last_video_analysis.as_ref() {
                    if analysis.chapters.is_empty() {
                        Ok(Reply::new(
                            Card::Voice,
                            "That video has no chapter markers.",
                        ))
                    } else {
                        let lines = analysis
                            .chapters
                            .iter()
                            .take(6)
                            .map(|c| {
                                format!(
                                    "{} {}",
                                    video::format_timestamp_ms(c.start_ms),
                                    c.title
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(". ");
                        Ok(Reply::new(Card::Voice, lines))
                    }
                } else {
                    Ok(Reply::new(
                        Card::Voice,
                        "Analyze a video first to list its chapters.",
                    ))
                }
            }
            VideoVoiceCommand::JumpToTimestamp { timestamp_ms, .. } => {
                if let Some(analysis) = self.last_video_analysis.as_ref() {
                    match VideoAdapter::excerpt_at(analysis, timestamp_ms, 30_000) {
                        Some(excerpt) => Ok(Reply::new(
                            Card::Voice,
                            format!(
                                "At {}: {}",
                                video::format_timestamp_ms(excerpt.start_ms),
                                clip(&excerpt.text, 220)
                            ),
                        )),
                        None => Ok(Reply::new(
                            Card::Voice,
                            format!(
                                "No transcript caption found around {}.",
                                video::format_timestamp_ms(timestamp_ms)
                            ),
                        )),
                    }
                } else {
                    Ok(Reply::new(
                        Card::Voice,
                        "Analyze a video first before jumping to a timestamp.",
                    ))
                }
            }
            VideoVoiceCommand::ReadTranscript { from_ms, .. } => {
                if let Some(analysis) = self.last_video_analysis.as_ref() {
                    let start = from_ms.unwrap_or(0);
                    match VideoAdapter::excerpt_at(analysis, start, 60_000) {
                        Some(excerpt) => Ok(Reply::new(Card::Voice, clip(&excerpt.text, 300))),
                        None => Ok(Reply::new(
                            Card::Voice,
                            "No transcript text is available for that video.",
                        )),
                    }
                } else {
                    Ok(Reply::new(
                        Card::Voice,
                        "Analyze a video first to read its transcript.",
                    ))
                }
            }
        }
    }

    // --- AI Tool Proposal Bridges ---

    pub(super) fn propose_board_tool(
        &self,
        action: &str,
        topic: Option<&str>,
    ) -> Result<(Action, String)> {
        let norm_action = action.trim().to_ascii_lowercase();
        let topic_clean = topic.unwrap_or_default().trim();
        let cmd = match norm_action.as_str() {
            "convene" | "start" | "open" => {
                if topic_clean.is_empty() {
                    return Err("Name a topic to convene the board.".into());
                }
                BoardCommand::Convene {
                    topic: topic_clean.to_owned(),
                    seats: Vec::new(),
                }
            }
            "vote" | "call_vote" => BoardCommand::CallVote {
                motion: (!topic_clean.is_empty()).then(|| topic_clean.to_owned()),
            },
            "tally" | "tally_vote" => BoardCommand::TallyVote,
            "summarize" | "summary" => BoardCommand::Summarize,
            "round" | "run_round" => BoardCommand::RunRound {
                prompt: (!topic_clean.is_empty()).then(|| topic_clean.to_owned()),
            },
            "next" | "next_speaker" => BoardCommand::NextSpeaker,
            "adjourn" | "end" | "close" => BoardCommand::Adjourn {
                decision: (!topic_clean.is_empty()).then(|| topic_clean.to_owned()),
            },
            "status" => BoardCommand::BoardStatus,
            "list" | "directors" => BoardCommand::ListDirectors,
            "decisions" | "past_decisions" => BoardCommand::PastDecisions {
                query: (!topic_clean.is_empty()).then(|| topic_clean.to_owned()),
                limit: Some(5),
            },
            _ => {
                let joined = format!("{action} {topic_clean}");
                board::parse_voice_command(joined.trim())
                    .ok_or("Unsupported Voice Board of Directors action.")?
            }
        };
        let summary = format!("Run Voice Board action ({norm_action})?");
        Ok((Action::Board(cmd), summary))
    }

    pub(super) fn propose_team_tool(
        &self,
        action: &str,
        name: Option<&str>,
        goal: Option<&str>,
    ) -> Result<(Action, String)> {
        let norm_action = action.trim().to_ascii_lowercase();
        let name_str = name.unwrap_or_default().trim();
        let goal_str = goal.unwrap_or_default().trim();
        let cmd = match norm_action.as_str() {
            "create" | "start" | "spin_up" => {
                let team_name = if name_str.is_empty() {
                    "working team".to_owned()
                } else {
                    name_str.to_owned()
                };
                let team_goal = (!goal_str.is_empty()).then(|| goal_str.to_owned());
                TeamCommand::CreateMultipleTeams {
                    teams: vec![teams::TeamSpec::new(team_name, team_goal)],
                }
            }
            "status" | "list" if name_str.is_empty() => TeamCommand::StatusAll,
            "status" | "list" => TeamCommand::StatusTeam {
                team: name_str.to_owned(),
            },
            "pause" if name_str.is_empty() || name_str.eq_ignore_ascii_case("all") => {
                TeamCommand::PauseAll
            }
            "pause" => TeamCommand::PauseTeam {
                team: name_str.to_owned(),
            },
            "resume" if name_str.is_empty() || name_str.eq_ignore_ascii_case("all") => {
                TeamCommand::ResumeAll
            }
            "resume" => TeamCommand::ResumeTeam {
                team: name_str.to_owned(),
            },
            "stop" | "cancel" if name_str.is_empty() || name_str.eq_ignore_ascii_case("all") => {
                TeamCommand::StopAll
            }
            "stop" | "cancel" => TeamCommand::StopTeam {
                team: name_str.to_owned(),
            },
            "direct" | "tell" if !name_str.is_empty() && !goal_str.is_empty() => {
                TeamCommand::DirectTeam {
                    team: name_str.to_owned(),
                    instruction: goal_str.to_owned(),
                }
            }
            _ => {
                let joined = format!("{action} {name_str} {goal_str}");
                teams::parse_voice_command(joined.trim())
                    .ok_or("Unsupported voice agent team action.")?
            }
        };
        let summary = format!("Run agent team action ({norm_action})?");
        Ok((Action::VoiceTeam(cmd), summary))
    }

    pub(super) fn propose_paperclip_tool(
        &self,
        action: &str,
        goal: Option<&str>,
    ) -> Result<(Action, String)> {
        let norm_action = action.trim().to_ascii_lowercase();
        let goal_str = goal.unwrap_or_default().trim();
        let cmd = match norm_action.as_str() {
            "status" | "overview" => PaperclipCommand::Overview,
            "agents" | "list_agents" => PaperclipCommand::ListAgents { active_only: false },
            "budgets" | "budget_status" => PaperclipCommand::BudgetStatus { agent: None },
            "tasks" | "list_tasks" => PaperclipCommand::ListTasks {
                filter: paperclip::TaskFilter::All,
            },
            "reclaim" => PaperclipCommand::ReclaimLeases,
            _ => {
                let combined = if goal_str.is_empty() {
                    action.trim().to_owned()
                } else {
                    format!("{} {}", action.trim(), goal_str)
                };
                paperclip::parse_voice_command(&combined)
                    .or_else(|| paperclip::parse_voice_command(goal_str))
                    .ok_or("Unsupported Paperclip coordination action.")?
            }
        };
        let summary = format!("Run Paperclip coordination action ({norm_action})?");
        Ok((Action::Paperclip(cmd), summary))
    }

    pub(super) fn propose_gateway_tool(
        &self,
        action: &str,
        channel: Option<&str>,
        message: Option<&str>,
    ) -> Result<(Action, String)> {
        let norm_action = action.trim().to_ascii_lowercase();
        let ch = channel.unwrap_or_default().trim();
        let msg = message.unwrap_or_default().trim();
        let parsed_platform = |s: &str| match s.to_ascii_lowercase().as_str() {
            "telegram" => Some(GatewayPlatform::Telegram),
            "discord" => Some(GatewayPlatform::Discord),
            "slack" => Some(GatewayPlatform::Slack),
            "webhook" => Some(GatewayPlatform::Webhook),
            _ => None,
        };
        let cmd = match norm_action.as_str() {
            "status" | "show" | "list" => GatewayCommand::ShowGateways,
            "check" | "poll" | "inbox" => GatewayCommand::CheckMessages {
                platform: parsed_platform(ch),
            },
            "pause" => GatewayCommand::Pause {
                platform: parsed_platform(ch),
            },
            "resume" => GatewayCommand::Resume {
                platform: parsed_platform(ch),
            },
            "send" => {
                if msg.is_empty() || ch.is_empty() {
                    return Err("Specify a gateway channel and message to send.".into());
                }
                if sensitive(msg) || self.providers.contains_key(msg) {
                    return Err("Keep credentials out of outbound gateway messages.".into());
                }
                let (platform, target) = if let Some((p, t)) = ch.split_once(':') {
                    (
                        parsed_platform(p.trim()).unwrap_or(GatewayPlatform::Slack),
                        t.trim().to_owned(),
                    )
                } else if let Some(p) = parsed_platform(ch) {
                    (p, "default".to_owned())
                } else {
                    (GatewayPlatform::Slack, ch.to_owned())
                };
                GatewayCommand::Send {
                    platform,
                    target,
                    text: msg.to_owned(),
                }
            }
            _ => {
                let joined = format!("{action} {ch} {msg}");
                gateways::parse_voice_command(joined.trim())
                    .ok_or("Unsupported messaging gateway action.")?
            }
        };
        let summary = match &cmd {
            GatewayCommand::Send {
                platform,
                target,
                text,
            } => format!(
                "Send a {platform} message to {} saying “{}”?",
                clip(target, 48),
                clip(text, 96)
            ),
            _ => format!("Run messaging gateway action ({norm_action})?"),
        };
        Ok((Action::Gateway(cmd), summary))
    }

    pub(super) fn propose_schedule_tool(
        &self,
        action: &str,
        spec: Option<&str>,
    ) -> Result<(Action, String)> {
        let now = now_epoch_secs();
        let norm_action = action.trim().to_ascii_lowercase();
        let spec_str = spec.unwrap_or_default().trim();
        let cmd = match norm_action.as_str() {
            "list" | "show" | "status" => ScheduleVoiceCommand::List,
            _ => {
                let combined = if spec_str.is_empty() {
                    action.trim().to_owned()
                } else {
                    format!("{} {}", action.trim(), spec_str)
                };
                scheduler::parse_voice_command(&combined, now)
                    .or_else(|| scheduler::parse_voice_command(spec_str, now))
                    .ok_or("Unsupported scheduler action or schedule expression.")?
            }
        };
        let summary = format!("Run schedule action ({norm_action})?");
        Ok((Action::Schedule(cmd), summary))
    }

    pub(super) fn propose_updater_tool(&self, action: &str) -> Result<(Action, String)> {
        let norm_action = action.trim().to_ascii_lowercase();
        let cmd = match norm_action.as_str() {
            "status" | "version" => UpdaterVoiceCommand::Update(UpdateVoiceCommand::ShowVersion),
            "check" => UpdaterVoiceCommand::Update(UpdateVoiceCommand::CheckForUpdates),
            "install" | "apply" => UpdaterVoiceCommand::Update(UpdateVoiceCommand::InstallUpdate),
            "rollback" | "revert" => {
                UpdaterVoiceCommand::Update(UpdateVoiceCommand::RollbackUpdate)
            }
            "list_models" | "models" => {
                UpdaterVoiceCommand::LocalModel(LocalModelVoiceCommand::ListModels)
            }
            "model_status" => UpdaterVoiceCommand::LocalModel(LocalModelVoiceCommand::ModelStatus),
            "channel_stable" => UpdaterVoiceCommand::Update(UpdateVoiceCommand::SetChannel {
                channel: ReleaseChannel::Stable,
            }),
            "channel_beta" => UpdaterVoiceCommand::Update(UpdateVoiceCommand::SetChannel {
                channel: ReleaseChannel::Beta,
            }),
            _ => updater::parse_voice_command(action)
                .ok_or("Unsupported updater or local model action.")?,
        };
        let summary = format!("Run BurnOS update action ({norm_action})?");
        Ok((Action::Updater(cmd), summary))
    }

    pub(super) fn propose_x_search_tool(
        &self,
        query: &str,
        mode: Option<&str>,
    ) -> Result<(Action, String)> {
        let q = query.trim();
        if q.is_empty() {
            return Err("Specify an X search query, post URL, or handle.".into());
        }
        let cmd = match mode.map(|m| m.trim().to_ascii_lowercase()).as_deref() {
            Some("post") => XVoiceCommand::ReadPost {
                target: q.to_owned(),
            },
            Some("thread") => XVoiceCommand::ReadThread {
                target: q.to_owned(),
            },
            Some("profile") => XVoiceCommand::ReadProfile {
                handle: q.trim_start_matches('@').to_owned(),
            },
            _ => x_search::parse_voice_command(q).unwrap_or_else(|| {
                XVoiceCommand::Search(XSearchQuery::parse(q).unwrap_or_else(|_| XSearchQuery::new(q)))
            }),
        };
        let summary = format!("Query X for “{}”?", clip(q, 80));
        Ok((Action::XSearch(cmd), summary))
    }

    pub(super) fn propose_video_tool(
        &self,
        action: &str,
        target: Option<&str>,
    ) -> Result<(Action, String)> {
        let norm_action = action.trim().to_ascii_lowercase();
        let tgt = target.unwrap_or_default().trim();
        let cmd = match norm_action.as_str() {
            "analyze" | "summarize" | "summary" if !tgt.is_empty() => {
                if tgt.starts_with("http://") || tgt.starts_with("https://") {
                    VideoVoiceCommand::AnalyzeUrl {
                        url: tgt.to_owned(),
                        focus_question: None,
                    }
                } else {
                    VideoVoiceCommand::AnalyzeLocalFile {
                        file_path: tgt.to_owned(),
                        focus_question: None,
                    }
                }
            }
            "chapters" => VideoVoiceCommand::ListChapters {
                target: (!tgt.is_empty()).then(|| tgt.to_owned()),
            },
            "transcript" => VideoVoiceCommand::ReadTranscript {
                target: (!tgt.is_empty()).then(|| tgt.to_owned()),
                from_ms: None,
            },
            "ask" if !tgt.is_empty() => VideoVoiceCommand::AskAboutVideo {
                target: None,
                question: tgt.to_owned(),
            },
            _ => {
                let joined = format!("{action} {tgt}");
                video::parse_voice_command(joined.trim())
                    .ok_or("Unsupported video analysis action.")?
            }
        };
        let summary = format!("Run video analysis ({norm_action})?");
        Ok((Action::Video(cmd), summary))
    }
}
