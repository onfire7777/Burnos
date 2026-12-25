//! Wave 2/4 capability bridges wired into Harness: Voice Board of Directors,
//! Multiple Voice Agent Teams, Paperclip Coordination, Messaging Gateways,
//! Scheduled Jobs, Updater & Local Models, X Search, Video Analysis,
//! explicit OS clipboard actions, and deep computer-use key-chord fallback.

use super::*;
use crate::adapters::{
    core::{
        AdapterError, CancelToken, HttpMethod, HttpRequest, HttpResponse, HttpTransport,
        ProgressSink, TimeoutBudget,
    },
    video::{self, VideoAdapter, VideoAnalyzeOptions, VideoVoiceCommand},
    x_search::{
        self, EnvXCredentialStore, XCommandOutput, XHttpClient, XHttpResponse, XSearchAdapter,
        XSearchQuery, XSortOrder, XVoiceCommand,
    },
};
use crate::board::{self, BoardCommand, BoardRoom};
use crate::desktop::deep_use;
use crate::gateways::{
    self, GatewayCommand, GatewayHub, Platform as GatewayPlatform,
    platforms::{
        GatewayHttpMethod, GatewayHttpRequest, GatewayTransport, GatewayTransportError,
        NativeHttpsTransport,
    },
};
use crate::models::Selection;
use crate::paperclip::{
    self, Coordinator as PaperclipCoordinator, PaperclipCommand, TaskFilter,
};
use crate::platform::clipboard as os_clipboard;
use crate::scheduler::{
    self, RunOutcome, Scheduler, SchedulerConfig, VoiceCommand as ScheduleVoiceCommand,
};
use crate::teams::{self, FloorGrant, TeamCommand, TeamManager};
use crate::updater::{
    self, LocalModelRegistry, LocalModelVoiceCommand, ModelRole, ModelSource, ReleaseChannel,
    UpdateVoiceCommand, Updater, VoiceCommand as UpdaterVoiceCommand,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(super) fn relative_cwd<'a>(root: &Path, cwd: &'a Path) -> &'a Path {
    if cwd.is_absolute() {
        cwd.strip_prefix(root).unwrap_or(Path::new(""))
    } else {
        cwd
    }
}

fn quarantine_corrupt_file(path: &Path) {
    if !path.is_file() {
        return;
    }
    let ts = now_epoch_secs();
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return;
    };
    let backup = path.with_file_name(format!("{name}.corrupt.{ts}"));
    let _ = std::fs::rename(path, backup);
}

/// Bridges `NativeHttpsTransport` into `adapters::core::HttpTransport`,
/// enforcing `allow_redirects == 0` and CRLF/NUL-free headers.
pub(super) struct NativeCoreHttpBridge {
    inner: NativeHttpsTransport,
}

impl NativeCoreHttpBridge {
    pub(super) fn new() -> Self {
        Self {
            inner: NativeHttpsTransport::new(),
        }
    }
}

impl HttpTransport for NativeCoreHttpBridge {
    fn execute(
        &self,
        req: &HttpRequest,
        budget: &TimeoutBudget,
        cancel: &CancelToken,
        _progress: Option<&dyn ProgressSink>,
    ) -> std::result::Result<HttpResponse, AdapterError> {
        cancel.check()?;
        if req.allow_redirects > 0 {
            return Err(AdapterError::PolicyDenied {
                reason: "Redirects are disabled for native adapter transport.".into(),
            });
        }
        let method = match req.method {
            HttpMethod::Get => GatewayHttpMethod::Get,
            HttpMethod::Post => GatewayHttpMethod::Post,
            HttpMethod::Delete => {
                return Err(AdapterError::PolicyDenied {
                    reason: "HTTP DELETE is not permitted on native adapter transport.".into(),
                });
            }
        };
        let mut headers = BTreeMap::new();
        for (k, v) in &req.headers {
            if k.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
                || v.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
            {
                return Err(AdapterError::PolicyDenied {
                    reason: "Invalid control character in HTTP header.".into(),
                });
            }
            headers.insert(k.clone(), v.clone());
        }
        let start = Instant::now();
        let deadline = budget.deadline_from(start);
        let timeout_secs = budget.remaining(deadline)?.as_secs().clamp(1, 30);
        let gw_req = GatewayHttpRequest {
            method,
            url: req.url.clone(),
            headers,
            body: req.body.clone(),
            timeout_secs,
            max_response_bytes: budget.max_response_bytes.min(2 * 1024 * 1024),
        };
        let gw_cancel = Cancel::default();
        if cancel.is_cancelled() {
            gw_cancel.store(true, Ordering::Release);
        }
        let resp = self
            .inner
            .send(&gw_req, &gw_cancel)
            .map_err(|err| match err {
                GatewayTransportError::Cancelled => AdapterError::Cancelled,
                GatewayTransportError::Timeout => AdapterError::Timeout {
                    stage: "http",
                    elapsed_ms: start.elapsed().as_millis() as u64,
                },
                GatewayTransportError::InvalidEndpoint { reason }
                | GatewayTransportError::SignatureInvalid { reason } => {
                    AdapterError::PolicyDenied { reason }
                }
                GatewayTransportError::SizeLimitExceeded { limit_bytes } => {
                    AdapterError::Transport {
                        message: format!("Response exceeded {limit_bytes} bytes."),
                    }
                }
                GatewayTransportError::Network { message }
                | GatewayTransportError::HttpStatus { message, .. }
                | GatewayTransportError::Protocol { message } => {
                    AdapterError::Transport { message }
                }
            })?;
        let lower_headers = resp
            .headers
            .into_iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .collect();
        Ok(HttpResponse {
            status: resp.status,
            final_url: req.url.clone(),
            headers: lower_headers,
            body: resp.body,
            truncated: false,
        })
    }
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
            let label = if service.eq_ignore_ascii_case("x") {
                "X".to_owned()
            } else {
                service.clone()
            };
            format!("{label} authentication is required first.")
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

pub(super) fn is_schedule_high_risk(cmd: &ScheduleVoiceCommand) -> bool {
    matches!(cmd, ScheduleVoiceCommand::Delete { .. })
}

pub(super) fn is_paperclip_high_risk(cmd: &PaperclipCommand) -> bool {
    matches!(
        cmd,
        PaperclipCommand::SetBudget { .. } | PaperclipCommand::RaiseBudget { .. }
    )
}

pub(super) fn is_updater_high_risk(cmd: &UpdaterVoiceCommand) -> bool {
    matches!(
        cmd,
        UpdaterVoiceCommand::Update(
            UpdateVoiceCommand::InstallUpdate
                | UpdateVoiceCommand::RollbackUpdate
                | UpdateVoiceCommand::SetAutoUpdate { enabled: true }
        ) | UpdaterVoiceCommand::LocalModel(
            LocalModelVoiceCommand::RemoveModel { .. }
                | LocalModelVoiceCommand::AddGgufModel { .. }
                | LocalModelVoiceCommand::AddServerModel { .. }
        )
    )
}

pub(super) fn has_explicit_schedule_cue(line: &str) -> bool {
    let plain = commands::polite(line);
    if [
        "every ",
        "daily ",
        "hourly ",
        "weekly ",
        "cron ",
        "schedule ",
        "create a scheduled ",
        "create a cron ",
        "add a cron ",
    ]
    .iter()
    .any(|p| plain.starts_with(p))
    {
        return true;
    }
    if [
        " every ",
        " daily ",
        " hourly ",
        " weekly ",
        " monthly ",
        " cron ",
    ]
    .iter()
    .any(|cue| plain.contains(cue))
    {
        return true;
    }
    if let Some((_, tail)) = plain.rsplit_once(" in ") {
        let mut parts = tail.split_whitespace();
        if let (Some(qty), Some(unit)) = (parts.next(), parts.next())
            && (number(qty).is_some() || matches!(qty, "a" | "an"))
            && matches!(
                unit,
                "second" | "seconds" | "sec" | "secs" | "minute" | "minutes" | "min" | "mins"
                    | "hour" | "hours" | "hr" | "hrs"
            )
        {
            return true;
        }
    }
    false
}

pub(super) fn parse_deep_key_chord(plain: &str) -> Option<crate::desktop::Command> {
    let semantic_shortcut = matches!(
        plain,
        "select all"
            | "close tab"
            | "close this tab"
            | "close the tab"
            | "reopen tab"
            | "reopen closed tab"
            | "reopen the tab"
            | "reopen last tab"
            | "redo"
            | "save"
            | "save file"
            | "save document"
            | "save as"
            | "command palette"
            | "open command palette"
            | "show command palette"
            | "focus address bar"
            | "focus the address bar"
            | "address bar"
            | "jump to address bar"
            | "reset zoom"
            | "actual size"
            | "paste"
            | "paste that"
            | "paste it"
            | "cut"
            | "cut that"
            | "cut it"
            | "copy"
    );
    let has_press_verb =
        plain.starts_with("press ") || plain.starts_with("hit ") || plain.starts_with("tap ");
    let explicit_key_intent = semantic_shortcut
        || has_press_verb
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
        match chord.key {
            Key::Char('z') => return Some(Command::Shortcut(Shortcut::Undo)),
            Key::Char('t') => return Some(Command::Shortcut(Shortcut::NewTab)),
            Key::Char('f') => return Some(Command::Shortcut(Shortcut::Find)),
            Key::Char('r') => return Some(Command::Shortcut(Shortcut::Reload)),
            Key::Char('=') => return Some(Command::Zoom(true)),
            Key::Char('-') => return Some(Command::Zoom(false)),
            Key::Char('[') => return Some(Command::Shortcut(Shortcut::Back)),
            Key::Char(']') => return Some(Command::Shortcut(Shortcut::Forward)),
            _ => return Some(Command::KeyChord(chord)),
        }
    }
    if has_ctrl
        && chord.key == Key::Tab
        && (chord.modifiers.len() == 1 || (chord.modifiers.len() == 2 && has_shift))
    {
        return Some(Command::SwitchTab(!has_shift));
    }
    if has_alt && chord.modifiers.len() == 1 {
        match chord.key {
            Key::Left => return Some(Command::Shortcut(Shortcut::Back)),
            Key::Right => return Some(Command::Shortcut(Shortcut::Forward)),
            _ => return Some(Command::KeyChord(chord)),
        }
    }
    if !chord.modifiers.is_empty() {
        return Some(Command::KeyChord(chord));
    }
    if !has_press_verb {
        return None;
    }
    let name = match chord.key {
        Key::Enter => "enter",
        Key::Tab => "tab",
        Key::Escape => "escape",
        Key::Space => "space",
        Key::Backspace => "backspace",
        Key::Delete => "delete",
        Key::Home => "home",
        Key::End => "end",
        Key::PageUp => "page up",
        Key::PageDown => "page down",
        Key::Up => "up",
        Key::Down => "down",
        Key::Left => "left",
        Key::Right => "right",
        _ => return Some(Command::KeyChord(chord)),
    };
    Some(Command::Press(name.to_owned()))
}

fn contains_secret_or_key(harness: &Harness, text: &str) -> bool {
    !text.is_empty() && (sensitive(text) || harness.providers.contains_key(text))
}

impl Harness {
    #[doc(hidden)]
    pub fn with_adapter_transport(
        mut self,
        transport: Option<Arc<dyn HttpTransport>>,
    ) -> Self {
        self.adapter_http = transport;
        self
    }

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
            let cfg = SchedulerConfig {
                utc_offset_secs: scheduler::local_utc_offset_secs(),
                ..SchedulerConfig::default()
            };
            self.scheduler = Scheduler::open_with_config(&self.store.dir, cfg).ok();
        }
        let models_path = self.store.dir.join("local_models.json");
        if models_path.exists() {
            self.local_models = LocalModelRegistry::load_from_file(&models_path).ok();
        }
    }

    fn board_room_mut(&mut self) -> Result<&mut BoardRoom> {
        if self.board_room.is_none() {
            let opened = match BoardRoom::open(&self.store.dir) {
                Ok(room) => room,
                Err(_) => {
                    quarantine_corrupt_file(&self.store.dir.join("board_directors.json"));
                    BoardRoom::open(&self.store.dir)?
                }
            };
            self.board_room = Some(opened);
        }
        let user_chair = self
            .preferred_user_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let room = self
            .board_room
            .as_mut()
            .ok_or("Board room is unavailable.")?;
        if let Some(chair) = user_chair {
            let _ = room.set_chair_name(chair);
        }
        Ok(room)
    }

    fn team_manager_mut(&mut self) -> Result<&mut TeamManager> {
        if self.team_manager.is_none() {
            let opened = match TeamManager::open(&self.store.dir) {
                Ok(mgr) => mgr,
                Err(_) => {
                    quarantine_corrupt_file(&self.store.dir.join("teams.json"));
                    TeamManager::open(&self.store.dir)?
                }
            };
            self.team_manager = Some(opened);
        }
        self.team_manager
            .as_mut()
            .ok_or_else(|| "Voice agent teams are unavailable.".into())
    }

    fn paperclip_mut(&mut self) -> Result<&mut PaperclipCoordinator> {
        if self.paperclip.is_none() {
            let opened = match PaperclipCoordinator::open(&self.store.dir) {
                Ok(coord) => coord,
                Err(_) => {
                    quarantine_corrupt_file(&self.store.dir.join("paperclip_state.json"));
                    PaperclipCoordinator::open(&self.store.dir)
                        .map_err(|e| format!("Paperclip coordinator error: {e}"))?
                }
            };
            self.paperclip = Some(opened);
        }
        self.paperclip
            .as_mut()
            .ok_or_else(|| "Paperclip coordinator is unavailable.".into())
    }

    fn gateway_hub_mut(&mut self) -> Result<&mut GatewayHub> {
        if self.gateway_hub.is_none() {
            let opened = match GatewayHub::live(&self.store.dir) {
                Ok(hub) => hub,
                Err(_) => {
                    quarantine_corrupt_file(&self.store.dir.join("gateways.json"));
                    GatewayHub::live(&self.store.dir)
                        .map_err(|e| format!("Messaging gateways unavailable: {e}"))?
                }
            };
            self.gateway_hub = Some(opened);
        }
        self.gateway_hub
            .as_mut()
            .ok_or_else(|| "Messaging gateways are unavailable.".into())
    }

    fn scheduler_mut(&mut self) -> Result<&mut Scheduler> {
        if self.scheduler.is_none() {
            let cfg = SchedulerConfig {
                utc_offset_secs: scheduler::local_utc_offset_secs(),
                ..SchedulerConfig::default()
            };
            let opened = match Scheduler::open_with_config(&self.store.dir, cfg) {
                Ok(sched) => sched,
                Err(_) => {
                    quarantine_corrupt_file(&self.store.dir.join("schedules.json"));
                    Scheduler::open_with_config(&self.store.dir, cfg)
                        .map_err(|e| format!("Scheduler unavailable: {e}"))?
                }
            };
            self.scheduler = Some(opened);
        }
        self.scheduler
            .as_mut()
            .ok_or_else(|| "Scheduler is unavailable.".into())
    }

    fn updater_mut(&mut self) -> &mut Updater {
        let dir = self.store.dir.join("updates");
        self.updater
            .get_or_insert_with(|| Updater::for_current_build(dir))
    }

    fn local_models_mut(&mut self) -> &mut LocalModelRegistry {
        let path = self.store.dir.join("local_models.json");
        self.local_models.get_or_insert_with(|| {
            match LocalModelRegistry::load_from_file(&path) {
                Ok(reg) => reg,
                Err(_) => {
                    quarantine_corrupt_file(&path);
                    LocalModelRegistry::new()
                }
            }
        })
    }

    fn save_local_models(&self) {
        if let Some(reg) = self.local_models.as_ref() {
            let path = self.store.dir.join("local_models.json");
            let _ = reg.save_to_file(&path);
        }
    }

    pub(super) fn paperclip_has_task(&self, id: u64) -> bool {
        self.paperclip
            .as_ref()
            .is_some_and(|c| c.dag().item(id).is_some())
    }

    pub(super) fn scheduler_has_job(&self, id: u64) -> bool {
        self.scheduler
            .as_ref()
            .is_some_and(|s| s.get_job(id).is_some())
    }

    pub(super) fn local_model_undo_is_newer_than(&self, provider_change_at: Instant) -> bool {
        self.last_local_model_change_at
            .is_some_and(|t| t > provider_change_at)
            && self.local_models.as_ref().is_some_and(|r| r.can_undo())
    }

    pub(super) fn custom_local_model_label(&self, for_chat: bool) -> Option<String> {
        let reg = self.local_models.as_ref()?;
        let cfg = if for_chat {
            reg.active_chat()
        } else {
            reg.active_agent()
        }?;
        Some(cfg.label.clone())
    }

    pub(super) fn active_custom_gguf_selection(&self, for_chat: bool) -> Option<Selection> {
        let reg = self.local_models.as_ref()?;
        let cfg = if for_chat {
            reg.active_chat()
        } else {
            reg.active_agent()
        }?;
        let models_dir = self.store.dir.join("models");
        match &cfg.source {
            ModelSource::GgufFile { path, sha256 }
                if path.parent() == Some(models_dir.as_path()) =>
            {
                let name = path.file_name()?.to_str()?.to_owned();
                let sha256 = sha256.as_deref().filter(|h| h.len() == 64)?.to_owned();
                Some(Selection::File { name, sha256 })
            }
            _ => None,
        }
    }

    pub(super) fn reset_custom_local_models_to_builtin(&mut self) {
        if let Some(reg) = self.local_models.as_mut()
            && (reg.active_chat().is_some() || reg.active_agent().is_some())
        {
            let _ = updater::execute_local_model_command(
                reg,
                &LocalModelVoiceCommand::UseBuiltIn {
                    role: ModelRole::Both,
                },
            );
            self.last_local_model_change_at = Some(Instant::now());
            self.save_local_models();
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

    pub(super) fn on_user_speech_end_capabilities(&mut self) {
        if let Some(mgr) = self.team_manager.as_mut() {
            mgr.clear_user_speech();
        }
    }

    pub(super) fn tick_scheduler_due(&mut self) {
        if let Some(sched) = self.scheduler.as_mut() {
            let due = sched.poll_due(now_epoch_secs());
            for run in due {
                self.pending_due_runs.push_back(run);
            }
        }
    }

    fn take_team_floor_grant(&mut self) -> Option<FloorGrant> {
        let mgr = self.team_manager.as_mut()?;
        mgr.poll_floor_for_delivery(now_epoch_secs())
    }

    pub(super) fn poll_capabilities(&mut self, occupied: bool) -> Option<Reply> {
        // Always tick due schedules into the pending queue regardless of speech/UI occupancy
        // so jobs are never lost to miss_grace_secs while muted or talking.
        self.tick_scheduler_due();

        if self.muted
            || self.dictating
            || !self.awake
            || self.input_off
            || self.has_pending()
            || occupied
        {
            return None;
        }
        if let Some(grant) = self.take_team_floor_grant() {
            return Some(Reply::new(Card::Task, clip(&grant.attributed_text, 330)));
        }
        if !self.has_active_work()
            && let Some(run) = self.pending_due_runs.pop_front()
        {
            let now = now_epoch_secs();
            if let Some(sched) = self.scheduler.as_mut() {
                let _ = sched.mark_running(run.job_id, &run.run_key, now);
            }
            let exec_result = self.run_compound_clause(&run.prompt);
            let finished = now_epoch_secs();
            match exec_result {
                Ok(reply) => {
                    let outcome = if reply.card == Card::Error {
                        RunOutcome::Failed {
                            error: clip(&reply.text, 160),
                        }
                    } else {
                        RunOutcome::Succeeded {
                            summary: clip(&reply.text, 160),
                        }
                    };
                    if let Some(sched) = self.scheduler.as_mut() {
                        let _ = sched.record_outcome(run.job_id, &run.run_key, outcome, finished);
                    }
                    let label = if run.job_name.trim().is_empty() {
                        format!("Scheduled job {}", run.job_id)
                    } else {
                        run.job_name
                    };
                    let text = if reply.text.trim().is_empty() {
                        format!("Ran {label}.")
                    } else {
                        format!("{label}: {}", clip(reply.text.trim(), 220))
                    };
                    return Some(Reply::new(
                        if reply.card == Card::Approval {
                            Card::Approval
                        } else {
                            Card::Task
                        },
                        text,
                    ));
                }
                Err(err) => {
                    let msg = err.to_string();
                    if let Some(sched) = self.scheduler.as_mut() {
                        let _ = sched.record_outcome(
                            run.job_id,
                            &run.run_key,
                            RunOutcome::Failed {
                                error: clip(&msg, 160),
                            },
                            finished,
                        );
                    }
                    return Some(Reply::new(
                        Card::Error,
                        format!("Scheduled job {} failed: {}", run.job_id, clip(&msg, 180)),
                    ));
                }
            }
        }
        None
    }

    // --- Direct Voice Command Routers ---

    fn board_session_active(&self) -> bool {
        self.board_room
            .as_ref()
            .is_some_and(BoardRoom::is_session_active)
    }

    pub(super) fn board_voice_command(&mut self, raw: &str) -> Result<Option<Reply>> {
        let session_active = self.board_session_active();
        let norm_lower = normal(raw);
        let polite_lower = commands::polite(&norm_lower);
        // Never hijack voice agent team directives or bare "next speaker" when no board session is active.
        if !session_active
            && (polite_lower == "next speaker"
                || (polite_lower.contains(" team")
                    && !polite_lower.contains("board")
                    && !polite_lower.contains("director")))
        {
            return Ok(None);
        }
        let cmd = if let Some(room) = self.board_room.as_ref() {
            board::parse_voice_command_with_context(raw, room.roster(), session_active)
        } else {
            board::parse_voice_command_with_context(raw, &[], false)
        };
        let Some(cmd) = cmd else {
            return Ok(None);
        };
        if !session_active
            && matches!(
                cmd,
                BoardCommand::AskDirector { .. } | BoardCommand::RemoveDirector { .. }
            )
            && !polite_lower.contains("board")
            && !polite_lower.contains("director")
            && (polite_lower.contains(" team")
                || polite_lower.contains(" agent")
                || polite_lower.contains(" task"))
        {
            return Ok(None);
        }
        self.perform_board(cmd).map(Some)
    }

    pub(super) fn teams_voice_command(&mut self, raw: &str) -> Result<Option<Reply>> {
        let Some(cmd) = teams::parse_voice_command(raw) else {
            return Ok(None);
        };
        self.perform_voice_team(cmd).map(Some)
    }

    fn paperclip_known_agents(&self) -> Vec<String> {
        let mut names = Vec::new();
        if let Some(coord) = self.paperclip.as_ref() {
            for agent in coord.agents() {
                if !agent.name.is_empty() {
                    names.push(agent.name.clone());
                }
                if !agent.id.is_empty() && agent.id != agent.name {
                    names.push(agent.id.clone());
                }
            }
        }
        names
    }

    pub(super) fn paperclip_priority_voice_command(&mut self, raw: &str) -> Result<Option<Reply>> {
        let known = self.paperclip_known_agents();
        let refs: Vec<&str> = known.iter().map(String::as_str).collect();
        let Some(cmd) = paperclip::parse_voice_command_with_agents(raw, &refs) else {
            return Ok(None);
        };
        // Yield "team status" / "how is the team doing" to Voice Agent Teams when teams exist.
        if matches!(cmd, PaperclipCommand::Overview) {
            let norm_lower = normal(raw);
            let polite_lower = commands::polite(&norm_lower);
            if (polite_lower == "team status" || polite_lower.contains("team doing"))
                && self
                    .team_manager
                    .as_ref()
                    .is_some_and(|m| !m.teams().is_empty())
            {
                return Ok(None);
            }
        }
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
        if is_paperclip_high_risk(&cmd) {
            let summary = format!("Update Paperclip budget ({})?", clip(raw.trim(), 96));
            return Ok(Some(self.review(Action::Paperclip(cmd), summary)));
        }
        self.perform_paperclip(cmd).map(Some)
    }

    pub(super) fn paperclip_voice_command(&mut self, raw: &str) -> Result<Option<Reply>> {
        let known = self.paperclip_known_agents();
        let refs: Vec<&str> = known.iter().map(String::as_str).collect();
        let Some(cmd) = paperclip::parse_voice_command_with_agents(raw, &refs) else {
            return Ok(None);
        };
        if is_paperclip_high_risk(&cmd) {
            let summary = format!("Update Paperclip budget ({})?", clip(raw.trim(), 96));
            return Ok(Some(self.review(Action::Paperclip(cmd), summary)));
        }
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
            if contains_secret_or_key(self, text) || contains_secret_or_key(self, target) {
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
        let offset = scheduler::local_utc_offset_secs();
        let Some(cmd) = scheduler::parse_voice_command_with_offset(raw, now, offset) else {
            return Ok(None);
        };
        if is_schedule_high_risk(&cmd) {
            let summary = format!("Delete scheduled job ({})?", clip(raw.trim(), 96));
            return Ok(Some(self.review(Action::Schedule(cmd), summary)));
        }
        self.perform_schedule(cmd).map(Some)
    }

    pub(super) fn updater_voice_command(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let Some(cmd) = updater::parse_voice_command(raw) else {
            return Ok(None);
        };
        let plain = commands::polite(line);
        if matches!(cmd, UpdaterVoiceCommand::LocalModel(LocalModelVoiceCommand::Undo))
            && !plain.contains("model")
        {
            let has_undo = self.local_models.as_ref().is_some_and(|reg| reg.can_undo());
            if !has_undo {
                return Ok(None);
            }
        }
        if matches!(cmd, UpdaterVoiceCommand::LocalModel(LocalModelVoiceCommand::Redo))
            && !plain.contains("model")
        {
            let has_redo = self.local_models.as_ref().is_some_and(|reg| reg.can_redo());
            if !has_redo {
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
                UpdaterVoiceCommand::Update(UpdateVoiceCommand::SetAutoUpdate { enabled: true }) => {
                    "Enable automatic network update checks?".to_owned()
                }
                UpdaterVoiceCommand::LocalModel(LocalModelVoiceCommand::RemoveModel { query }) => {
                    format!("Remove custom local model “{}”?", clip(query, 64))
                }
                UpdaterVoiceCommand::LocalModel(LocalModelVoiceCommand::AddGgufModel {
                    gguf_path,
                    ..
                }) => format!("Register custom GGUF model “{}”?", clip(gguf_path, 64)),
                UpdaterVoiceCommand::LocalModel(LocalModelVoiceCommand::AddServerModel {
                    model_id,
                    ..
                }) => format!("Register local server model “{}”?", clip(model_id, 64)),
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

    pub(super) fn read_clipboard_for_tool(&mut self) -> Reply {
        if let Some(reply) = self.explicit_clipboard_command("read my clipboard") {
            if reply.text != "Your clipboard is empty." {
                return reply;
            }
            if let Some(hist) = self.clipboard_history_command("what did i copy earlier")
                && hist.text != "There's nothing copied yet."
            {
                return hist;
            }
            return reply;
        }
        Reply::new(Card::Voice, "Your clipboard is empty.")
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
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        Reply::new(Card::Voice, "Your clipboard is empty.")
                    } else if sensitive(trimmed) || self.providers.contains_key(trimmed) {
                        let _ = self.clipboard_history.capture(
                            now_ms,
                            crate::clipboard_history::Policy::Protected,
                            Vec::new,
                        );
                        Reply::new(
                            Card::Credential,
                            "That clipboard item looks sensitive, so I hid it.",
                        )
                    } else {
                        let preview = clip(trimmed, 220);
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
        let reply = {
            let room = self.board_room_mut()?;
            let reply = room.handle_command_offline(cmd)?;
            if reply.active_speaker.is_some() {
                let _ = room.complete_current_turn(reply.generation);
            }
            reply
        };
        if reply.interrupt_audio {
            self.bump_speech();
        }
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
        if reply.preempted {
            self.bump_speech();
        }
        Ok(Reply::new(Card::Task, reply.spoken))
    }

    pub(super) fn perform_paperclip(&mut self, cmd: PaperclipCommand) -> Result<Reply> {
        let coord = self.paperclip_mut()?;
        let reply = coord.execute(cmd, paperclip::current_epoch_secs());
        if reply.ok {
            Ok(Reply::new(Card::Task, reply.spoken))
        } else {
            Err(reply.spoken.into())
        }
    }

    pub(super) fn perform_gateway(&mut self, cmd: GatewayCommand) -> Result<Reply> {
        if let GatewayCommand::Send {
            ref target,
            ref text,
            ..
        } = cmd
            && (contains_secret_or_key(self, text) || contains_secret_or_key(self, target))
        {
            return Err("Keep credentials out of outbound gateway messages.".into());
        }
        let hub = self.gateway_hub_mut()?;
        let cancel = Cancel::default();
        match hub.execute_command(cmd, &cancel) {
            Ok(reply) => Ok(Reply::new(Card::Voice, reply.spoken)),
            Err(err) => Err(err.to_string().into()),
        }
    }

    pub(super) fn perform_schedule(&mut self, cmd: ScheduleVoiceCommand) -> Result<Reply> {
        let res = {
            let sched = self.scheduler_mut()?;
            sched
                .execute_voice_command(cmd, now_epoch_secs())
                .map_err(|e| e.to_string())?
        };
        for run in res.triggered_runs {
            self.pending_due_runs.push_back(run);
        }
        Ok(Reply::new(Card::Task, res.spoken))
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
                        if !updater.policy().network_opt_in {
                            format!(
                                "Offline update check: running {}. Automatic network checks are off by default.",
                                updater.installed().summary()
                            )
                        } else {
                            match updater.check_now(&updater::OfflineTransport) {
                                Ok(updater::CheckOutcome::OfflineSkipped) => {
                                    "Automatic update checks are offline by default.".into()
                                }
                                Ok(updater::CheckOutcome::Checked { comparison, .. }) => {
                                    format!("Update check complete: {comparison:?}.")
                                }
                                Err(_) => {
                                    format!(
                                        "Running {}. No remote update server is configured.",
                                        updater.installed().summary()
                                    )
                                }
                            }
                        }
                    }
                    UpdateVoiceCommand::InstallUpdate => {
                        if updater.staged().is_none() {
                            "No update is staged yet. Check for or stage an update first.".into()
                        } else {
                            match updater.install_staged_update() {
                                Ok(receipt) => format!(
                                    "Installed BurnOS {} ({}). Restart BurnOS to launch the updated binary.",
                                    receipt.version, receipt.build_id
                                ),
                                Err(err) => format!("Update installation could not complete: {err}"),
                            }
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
                let mutates = !matches!(
                    lcmd,
                    LocalModelVoiceCommand::ListModels
                        | LocalModelVoiceCommand::ModelStatus
                        | LocalModelVoiceCommand::ExportConfig { .. }
                );
                let reg = self.local_models_mut();
                match updater::execute_local_model_command(reg, &lcmd) {
                    Ok(msg) => {
                        if mutates {
                            self.last_local_model_change_at = Some(Instant::now());
                        }
                        self.save_local_models();
                        Ok(Reply::new(Card::Models, msg))
                    }
                    Err(err) => Err(err.to_string().into()),
                }
            }
        }
    }

    pub(super) fn perform_x_search(&mut self, cmd: XVoiceCommand) -> Result<Reply> {
        let creds = Arc::new(EnvXCredentialStore::system());
        let adapter = match self.adapter_http.as_ref() {
            Some(transport) => XSearchAdapter::with_transport(Arc::clone(transport), creds),
            None => XSearchAdapter::new(Arc::new(OfflineXHttpClient), creds),
        };
        let cancel = CancelToken::standalone();
        match adapter.execute_voice_command(cmd, &cancel, None) {
            Ok(result) => Ok(Reply::new(Card::Voice, format_x_output(&result.data))),
            Err(err) => Ok(Reply::new(Card::Voice, adapter_error_text(&err))),
        }
    }

    fn video_adapter(&self) -> VideoAdapter {
        match self.adapter_http.as_ref() {
            Some(transport) => VideoAdapter::with_transport(Arc::clone(transport)),
            None => VideoAdapter::offline(),
        }
    }

    fn ensure_video_target_analyzed(
        &mut self,
        target: Option<&str>,
        adapter: &VideoAdapter,
        cancel: &CancelToken,
    ) -> Result<()> {
        let Some(t) = target.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let already_loaded = self.last_video_analysis.as_ref().is_some_and(|a| {
            a.source_id == t
                || a.title.eq_ignore_ascii_case(t)
                || crate::adapters::video::parse_video_url(t)
                    .ok()
                    .is_some_and(|parsed| match parsed {
                        crate::adapters::video::RemoteVideoTarget::YouTube {
                            video_id,
                            canonical_url,
                            ..
                        }
                        | crate::adapters::video::RemoteVideoTarget::Vimeo {
                            video_id,
                            canonical_url,
                            ..
                        } => video_id == a.source_id || canonical_url == a.source_id,
                    })
        });
        if already_loaded {
            return Ok(());
        }
        if t.starts_with("http://") || t.starts_with("https://") {
            let result = adapter
                .analyze_url(t, VideoAnalyzeOptions::default(), cancel, None)
                .map_err(|e| adapter_error_text(&e))?;
            self.last_video_analysis = Some(result.data);
        } else {
            let cwd = self.cwd();
            let base = relative_cwd(&self.workspace, &cwd);
            let rel = base.join(t);
            let resolved = tools::resolve(&self.workspace, &rel)
                .map_err(|_| "That video file couldn't be opened inside this workspace.")?;
            let result = adapter
                .analyze_local_file(&resolved, VideoAnalyzeOptions::default(), cancel, None)
                .map_err(|e| adapter_error_text(&e))?;
            self.last_video_analysis = Some(result.data);
        }
        Ok(())
    }

    pub(super) fn perform_video(&mut self, cmd: VideoVoiceCommand) -> Result<Reply> {
        let adapter = self.video_adapter();
        let cancel = CancelToken::standalone();
        match cmd {
            VideoVoiceCommand::AnalyzeLocalFile {
                file_path,
                focus_question,
            } => {
                let cwd = self.cwd();
                let base = relative_cwd(&self.workspace, &cwd);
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
            VideoVoiceCommand::AnalyzeUrl {
                url,
                focus_question,
            } => match adapter.analyze_url(&url, VideoAnalyzeOptions::default(), &cancel, None) {
                Ok(result) => {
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
                Err(err) => Ok(Reply::new(Card::Voice, adapter_error_text(&err))),
            },
            VideoVoiceCommand::AskAboutVideo { target, question } => {
                if let Err(err) =
                    self.ensure_video_target_analyzed(target.as_deref(), &adapter, &cancel)
                {
                    return Ok(Reply::new(Card::Voice, err.to_string()));
                }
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
            VideoVoiceCommand::ListChapters { target } => {
                if let Err(err) =
                    self.ensure_video_target_analyzed(target.as_deref(), &adapter, &cancel)
                {
                    return Ok(Reply::new(Card::Voice, err.to_string()));
                }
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
            VideoVoiceCommand::JumpToTimestamp {
                target,
                timestamp_ms,
            } => {
                if let Err(err) =
                    self.ensure_video_target_analyzed(target.as_deref(), &adapter, &cancel)
                {
                    return Ok(Reply::new(Card::Voice, err.to_string()));
                }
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
            VideoVoiceCommand::ReadTranscript { target, from_ms } => {
                if let Err(err) =
                    self.ensure_video_target_analyzed(target.as_deref(), &adapter, &cancel)
                {
                    return Ok(Reply::new(Card::Voice, err.to_string()));
                }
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
        let topic_clean = topic.unwrap_or_default().trim();
        if contains_secret_or_key(self, action) || contains_secret_or_key(self, topic_clean) {
            return Err("Keep credentials out of board commands.".into());
        }
        let norm_action = action.trim().to_ascii_lowercase();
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
            "ask_director" | "ask" => {
                if topic_clean.is_empty() {
                    return Err("Name a director to ask.".into());
                }
                BoardCommand::AskDirector {
                    target: topic_clean.to_owned(),
                    prompt: None,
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
            "yield" => BoardCommand::Yield,
            "interrupt" => BoardCommand::Interrupt {
                note: (!topic_clean.is_empty()).then(|| topic_clean.to_owned()),
            },
            "pause" => BoardCommand::Pause,
            "resume" => BoardCommand::Resume,
            "add_director" => {
                if topic_clean.is_empty() {
                    return Err("Name the director seat to add.".into());
                }
                BoardCommand::AddDirector {
                    name: topic_clean.to_owned(),
                    mandate: None,
                    voice_hint: None,
                    model_hint: None,
                }
            }
            "remove_director" => {
                if topic_clean.is_empty() {
                    return Err("Name the director seat to remove.".into());
                }
                BoardCommand::RemoveDirector {
                    target: topic_clean.to_owned(),
                }
            }
            "reset_directors" => BoardCommand::ResetDirectors,
            "adjourn" | "end" | "close" => BoardCommand::Adjourn {
                decision: (!topic_clean.is_empty()).then(|| topic_clean.to_owned()),
            },
            "status" | "board_status" => BoardCommand::BoardStatus,
            "list" | "directors" | "list_directors" => BoardCommand::ListDirectors,
            "decisions" | "past_decisions" => BoardCommand::PastDecisions {
                query: (!topic_clean.is_empty()).then(|| topic_clean.to_owned()),
                limit: Some(5),
            },
            _ => {
                let joined = format!("{} {}", action.replace('_', " "), topic_clean);
                let session_active = self.board_session_active();
                let roster = self
                    .board_room
                    .as_ref()
                    .map(|r| r.roster())
                    .unwrap_or(&[]);
                board::parse_voice_command_with_context(joined.trim(), roster, session_active)
                    .or_else(|| board::parse_voice_command_with_context(joined.trim(), roster, true))
                    .ok_or("Unsupported Voice Board of Directors action.")?
            }
        };
        let summary = if topic_clean.is_empty() {
            format!("Run Voice Board action ({norm_action})?")
        } else {
            format!(
                "Run Voice Board action ({norm_action}: “{}”)?",
                clip(topic_clean, 72)
            )
        };
        Ok((Action::Board(cmd), summary))
    }

    pub(super) fn propose_team_tool(
        &self,
        action: &str,
        name: Option<&str>,
        goal: Option<&str>,
    ) -> Result<(Action, String)> {
        let name_str = name.unwrap_or_default().trim();
        let goal_str = goal.unwrap_or_default().trim();
        if contains_secret_or_key(self, action)
            || contains_secret_or_key(self, name_str)
            || contains_secret_or_key(self, goal_str)
        {
            return Err("Keep credentials out of voice team commands.".into());
        }
        let norm_action = action.trim().to_ascii_lowercase();
        let cmd = match norm_action.as_str() {
            "create" | "start" | "spin_up" | "create_team" => {
                let team_name = if name_str.is_empty() {
                    "working team".to_owned()
                } else {
                    name_str.to_owned()
                };
                TeamCommand::CreateTeam {
                    name: team_name,
                    goal: goal_str.to_owned(),
                    members: Vec::new(),
                }
            }
            "status" | "list" | "status_all" if name_str.is_empty() => TeamCommand::StatusAll,
            "status" | "list" | "status_team" => TeamCommand::StatusTeam {
                team: name_str.to_owned(),
            },
            "pause" | "pause_all" if name_str.is_empty() || name_str.eq_ignore_ascii_case("all") => {
                TeamCommand::PauseAll
            }
            "pause" | "pause_team" => TeamCommand::PauseTeam {
                team: name_str.to_owned(),
            },
            "resume" | "resume_all"
                if name_str.is_empty() || name_str.eq_ignore_ascii_case("all") =>
            {
                TeamCommand::ResumeAll
            }
            "resume" | "resume_team" => TeamCommand::ResumeTeam {
                team: name_str.to_owned(),
            },
            "stop" | "cancel" | "stop_all"
                if name_str.is_empty() || name_str.eq_ignore_ascii_case("all") =>
            {
                TeamCommand::StopAll
            }
            "stop" | "cancel" | "stop_team" => TeamCommand::StopTeam {
                team: name_str.to_owned(),
            },
            "mute" | "mute_team" if !name_str.is_empty() => TeamCommand::MuteTeam {
                team: name_str.to_owned(),
            },
            "unmute" | "unmute_team" if !name_str.is_empty() => TeamCommand::UnmuteTeam {
                team: name_str.to_owned(),
            },
            "artifacts" | "read_artifacts" if !name_str.is_empty() => TeamCommand::ReadArtifacts {
                team: name_str.to_owned(),
            },
            "handoffs" | "show_handoffs" => TeamCommand::ShowHandoffs {
                team: (!name_str.is_empty()).then(|| name_str.to_owned()),
            },
            "handoff" if !name_str.is_empty() && !goal_str.is_empty() => TeamCommand::Handoff {
                from: name_str.to_owned(),
                to: goal_str.to_owned(),
                instructions: None,
            },
            "floor_status" => TeamCommand::FloorStatus,
            "next_speaker" => TeamCommand::NextSpeaker,
            "stop_speaking" => TeamCommand::StopSpeaking,
            "clear_finished" => TeamCommand::ClearFinished,
            "direct" | "tell" | "direct_team" if !name_str.is_empty() && !goal_str.is_empty() => {
                TeamCommand::DirectTeam {
                    team: name_str.to_owned(),
                    instruction: goal_str.to_owned(),
                }
            }
            _ => {
                let joined = format!("{} {} {}", action.replace('_', " "), name_str, goal_str);
                teams::parse_voice_command(joined.trim())
                    .ok_or("Unsupported voice agent team action.")?
            }
        };
        let detail = [name_str, goal_str]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" — ");
        let summary = if detail.is_empty() {
            format!("Run agent team action ({norm_action})?")
        } else {
            format!(
                "Run agent team action ({norm_action}: “{}”)?",
                clip(&detail, 72)
            )
        };
        Ok((Action::VoiceTeam(cmd), summary))
    }

    pub(super) fn propose_paperclip_tool(
        &self,
        action: &str,
        goal: Option<&str>,
    ) -> Result<(Action, String)> {
        let goal_str = goal.unwrap_or_default().trim();
        if contains_secret_or_key(self, action) || contains_secret_or_key(self, goal_str) {
            return Err("Keep credentials out of Paperclip coordination commands.".into());
        }
        let norm_action = action.trim().to_ascii_lowercase();
        let cmd = match norm_action.as_str() {
            "status" | "overview" => PaperclipCommand::Overview,
            "agents" | "list_agents" => PaperclipCommand::ListAgents {
                active_only: goal_str.eq_ignore_ascii_case("active"),
            },
            "budgets" | "budget_status" => PaperclipCommand::BudgetStatus {
                agent: (!goal_str.is_empty()).then(|| goal_str.to_owned()),
            },
            "tasks" | "list_tasks" => {
                let filter = match goal_str.to_ascii_lowercase().as_str() {
                    "ready" => TaskFilter::Ready,
                    "blocked" => TaskFilter::Blocked,
                    "active" | "in_progress" => TaskFilter::Active,
                    "done" | "completed" => TaskFilter::Completed,
                    _ => TaskFilter::All,
                };
                PaperclipCommand::ListTasks { filter }
            }
            "blocked_tasks" => PaperclipCommand::ListTasks {
                filter: TaskFilter::Blocked,
            },
            "ready_tasks" => PaperclipCommand::ListTasks {
                filter: TaskFilter::Ready,
            },
            "reclaim" | "reclaim_leases" => PaperclipCommand::ReclaimLeases,
            "pause_agent" if !goal_str.is_empty() => PaperclipCommand::PauseAgent {
                agent: goal_str.to_owned(),
            },
            "resume_agent" if !goal_str.is_empty() => PaperclipCommand::ResumeAgent {
                agent: goal_str.to_owned(),
            },
            "retire_agent" if !goal_str.is_empty() => PaperclipCommand::RetireAgent {
                agent: goal_str.to_owned(),
            },
            "agent_status" if !goal_str.is_empty() => PaperclipCommand::AgentStatus {
                agent: goal_str.to_owned(),
            },
            _ => {
                let known = self.paperclip_known_agents();
                let refs: Vec<&str> = known.iter().map(String::as_str).collect();
                let spaced_action = action.trim().replace('_', " ");
                let combined = if goal_str.is_empty() {
                    spaced_action
                } else {
                    format!("{spaced_action} {goal_str}")
                };
                paperclip::parse_voice_command_with_agents(&combined, &refs)
                    .or_else(|| paperclip::parse_voice_command_with_agents(goal_str, &refs))
                    .ok_or("Unsupported Paperclip coordination action.")?
            }
        };
        let summary = if goal_str.is_empty() {
            format!("Run Paperclip coordination action ({norm_action})?")
        } else {
            format!(
                "Run Paperclip coordination action ({norm_action}: “{}”)?",
                clip(goal_str, 72)
            )
        };
        Ok((Action::Paperclip(cmd), summary))
    }

    pub(super) fn propose_gateway_tool(
        &self,
        action: &str,
        channel: Option<&str>,
        message: Option<&str>,
    ) -> Result<(Action, String)> {
        let ch = channel.unwrap_or_default().trim();
        let msg = message.unwrap_or_default().trim();
        if contains_secret_or_key(self, action)
            || contains_secret_or_key(self, ch)
            || contains_secret_or_key(self, msg)
        {
            return Err("Keep credentials out of outbound gateway messages.".into());
        }
        let norm_action = action.trim().to_ascii_lowercase();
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
                let (platform, target) = if let Some((p, t)) = ch.split_once(':') {
                    (
                        parsed_platform(p.trim()).unwrap_or(GatewayPlatform::Slack),
                        t.trim().to_owned(),
                    )
                } else if let Some(p) = parsed_platform(ch) {
                    (p, String::new())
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
                let joined = format!("{} {} {}", action.replace('_', " "), ch, msg);
                gateways::parse_voice_command(joined.trim())
                    .ok_or("Unsupported messaging gateway action.")?
            }
        };
        // Screen the final resolved Send command regardless of which branch produced it.
        if let GatewayCommand::Send {
            ref target,
            ref text,
            ..
        } = cmd
            && (contains_secret_or_key(self, target) || contains_secret_or_key(self, text))
        {
            return Err("Keep credentials out of outbound gateway messages.".into());
        }
        let summary = match &cmd {
            GatewayCommand::Send {
                platform,
                target,
                text,
            } => {
                let dest = if target.is_empty() {
                    "default destination".to_owned()
                } else {
                    clip(target, 48)
                };
                format!(
                    "Send a {platform} message to {dest} saying “{}”?",
                    clip(text, 96)
                )
            }
            _ => format!("Run messaging gateway action ({norm_action})?"),
        };
        Ok((Action::Gateway(cmd), summary))
    }

    pub(super) fn propose_schedule_tool(
        &self,
        action: &str,
        spec: Option<&str>,
    ) -> Result<(Action, String)> {
        let spec_str = spec.unwrap_or_default().trim();
        if contains_secret_or_key(self, action) || contains_secret_or_key(self, spec_str) {
            return Err("Keep credentials out of scheduled jobs.".into());
        }
        let now = now_epoch_secs();
        let offset = scheduler::local_utc_offset_secs();
        let norm_action = action.trim().to_ascii_lowercase();
        let norm_job_ref = |s: &str| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                String::new()
            } else if trimmed.chars().all(|c| c.is_ascii_digit()) {
                format!("job {trimmed}")
            } else {
                trimmed.to_owned()
            }
        };
        let cmd = match norm_action.as_str() {
            "list" | "show" | "status" => ScheduleVoiceCommand::List,
            "create" | "schedule" | "add" => {
                if spec_str.is_empty() {
                    return Err("Specify the task and schedule expression.".into());
                }
                scheduler::parse_voice_command_with_offset(
                    &format!("schedule {spec_str}"),
                    now,
                    offset,
                )
                .or_else(|| scheduler::parse_voice_command_with_offset(spec_str, now, offset))
                .ok_or("Unsupported schedule expression.")?
            }
            "pause" => {
                let target = norm_job_ref(spec_str);
                scheduler::parse_voice_command_with_offset(&format!("pause {target}"), now, offset)
                    .ok_or("Specify which scheduled job to pause.")?
            }
            "resume" => {
                let target = norm_job_ref(spec_str);
                scheduler::parse_voice_command_with_offset(&format!("resume {target}"), now, offset)
                    .ok_or("Specify which scheduled job to resume.")?
            }
            "delete" | "remove" | "cancel" => {
                let target = norm_job_ref(spec_str);
                scheduler::parse_voice_command_with_offset(&format!("delete {target}"), now, offset)
                    .ok_or("Specify which scheduled job to delete.")?
            }
            "run" | "run_now" | "trigger" => {
                let target = norm_job_ref(spec_str);
                scheduler::parse_voice_command_with_offset(
                    &format!("trigger {target} now"),
                    now,
                    offset,
                )
                .ok_or("Specify which scheduled job to run now.")?
            }
            "inspect" => {
                let target = norm_job_ref(spec_str);
                scheduler::parse_voice_command_with_offset(
                    &format!("show next runs for {target}"),
                    now,
                    offset,
                )
                .ok_or("Specify which scheduled job to inspect.")?
            }
            "skip" | "skip_next" => {
                let target = norm_job_ref(spec_str);
                scheduler::parse_voice_command_with_offset(
                    &format!("skip next run for {target}"),
                    now,
                    offset,
                )
                .ok_or("Specify which scheduled job to skip.")?
            }
            _ => {
                let spaced = action.trim().replace('_', " ");
                let combined = if spec_str.is_empty() {
                    spaced
                } else {
                    format!("{spaced} {spec_str}")
                };
                scheduler::parse_voice_command_with_offset(&combined, now, offset)
                    .or_else(|| scheduler::parse_voice_command_with_offset(spec_str, now, offset))
                    .ok_or("Unsupported scheduler action or schedule expression.")?
            }
        };
        let summary = if spec_str.is_empty() {
            format!("Run schedule action ({norm_action})?")
        } else {
            format!(
                "Run schedule action ({norm_action}: “{}”)?",
                clip(spec_str, 72)
            )
        };
        Ok((Action::Schedule(cmd), summary))
    }

    pub(super) fn propose_updater_tool(&self, action: &str) -> Result<(Action, String)> {
        if contains_secret_or_key(self, action) {
            return Err("Keep credentials out of updater commands.".into());
        }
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
            _ => updater::parse_voice_command(&action.replace('_', " "))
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
        if contains_secret_or_key(self, q) {
            return Err("Keep credentials out of X search queries.".into());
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
            Some("relevancy" | "top") => {
                let parsed = XSearchQuery::parse(q)
                    .map_err(|e| adapter_error_text(&e))?
                    .sort_order(XSortOrder::Relevancy);
                XVoiceCommand::Search(parsed)
            }
            _ => match x_search::parse_voice_command(q) {
                Some(parsed) => parsed,
                None => {
                    let parsed =
                        XSearchQuery::parse(q).map_err(|e| adapter_error_text(&e))?;
                    XVoiceCommand::Search(parsed)
                }
            },
        };
        let summary = format!("Query X for “{}”?", clip(q, 80));
        Ok((Action::XSearch(cmd), summary))
    }

    pub(super) fn propose_video_tool(
        &self,
        action: &str,
        target: Option<&str>,
    ) -> Result<(Action, String)> {
        let tgt = target.unwrap_or_default().trim();
        if contains_secret_or_key(self, action) || contains_secret_or_key(self, tgt) {
            return Err("Keep credentials out of video analysis commands.".into());
        }
        let norm_action = action.trim().to_ascii_lowercase();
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
                let joined = format!("{} {}", action.replace('_', " "), tgt);
                video::parse_voice_command(joined.trim())
                    .ok_or("Unsupported video analysis action.")?
            }
        };
        let summary = if tgt.is_empty() {
            format!("Run video analysis ({norm_action})?")
        } else {
            format!("Run video analysis ({norm_action}: “{}”)?", clip(tgt, 72))
        };
        Ok((Action::Video(cmd), summary))
    }
}
