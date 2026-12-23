#![forbid(unsafe_code)]

use crate::support::orchestration::{
    browser::{
        BrowserClickEffect, BrowserElement, BrowserSessionConfig, BrowserTabConfig, PageDefinition,
    },
    desktop::{AppClickEffect, AppControl, AppKind, AppWindowConfig},
    world::{FixtureWorld, nz},
};
use burnos::orchestration::{
    AppContext, AppId, BrowserContext, ControlId, LabelId, LoadState, OperationId, OriginId,
    OwnerId, PageId, ProcessId, Scope, SessionId, SlotId, TabId, Target, UtteranceId, WindowId,
    WorkflowId,
};
use std::num::NonZeroU16;

/// Handle bundle for the standard fictional browser + multi-app workspace fixture.
#[derive(Clone, Copy, Debug)]
pub struct WorkspaceIds {
    pub scope: Scope,
    pub utterance: UtteranceId,

    // Browser contexts & pages
    pub browser_tab_intake: BrowserContext,
    pub browser_tab_reference: BrowserContext,
    pub external_origin: OriginId,
    pub page_intake: PageId,
    pub page_receipt: PageId,
    pub page_broken: PageId,
    pub page_external: PageId,

    // Browser controls
    pub web_title_field: ControlId,
    pub web_notes_field: ControlId,
    pub web_agree_toggle: ControlId,
    pub web_submit_btn: ControlId,
    pub web_external_link: ControlId,
    pub web_protected_field: ControlId,
    pub web_receipt_text: ControlId,
    pub web_back_link: ControlId,

    // Desktop apps
    pub editor: AppContext,
    pub terminal: AppContext,
    pub notes: AppContext,
    pub mail: AppContext,
    pub chat: AppContext,

    // Editor controls
    pub editor_body: ControlId,
    pub editor_save_btn: ControlId,
    pub editor_status: ControlId,
    pub editor_apply_first: ControlId,
    pub editor_apply_second: ControlId,
    pub editor_paste_btn: ControlId,
    pub editor_vault_btn: ControlId,

    // Terminal controls
    pub term_output: ControlId,
    pub term_run_btn: ControlId,
    pub term_copy_btn: ControlId,

    // Notes controls
    pub notes_body: ControlId,
    pub notes_save_btn: ControlId,
    pub notes_status: ControlId,

    // Mail controls
    pub mail_to: ControlId,
    pub mail_body: ControlId,
    pub mail_send_btn: ControlId,
    pub mail_status: ControlId,

    // Chat controls
    pub chat_channel: ControlId,
    pub chat_input: ControlId,
    pub chat_send_btn: ControlId,

    // Labels (including shared duplicate label)
    pub label_apply: LabelId,

    // Slots
    pub slot_intake_title: SlotId,
    pub slot_receipt_copy: SlotId,
    pub slot_term_copy: SlotId,
    pub slot_mail_body: SlotId,
}

impl WorkspaceIds {
    pub fn op(&self, step: u16, sequence: u16) -> OperationId {
        OperationId {
            scope: self.scope,
            step: NonZeroU16::new(step).expect("non-zero step"),
            sequence: NonZeroU16::new(sequence).expect("non-zero sequence"),
        }
    }
}

/// Build a deterministic multi-app + multi-tab browser fixture using fictional data.
pub fn build_workspace_fixture(start_ms: u64) -> (FixtureWorld, WorkspaceIds) {
    let world = FixtureWorld::new(start_ms);

    let scope = Scope {
        owner: OwnerId(nz(1)),
        workflow: WorkflowId(nz(10)),
        generation: 1,
    };
    let utterance = UtteranceId(nz(100));

    let session = SessionId(nz(1));
    let origin_portal = OriginId(nz(1));
    let external_origin = OriginId(nz(2));
    let tab_intake = TabId(nz(1));
    let tab_reference = TabId(nz(2));

    let page_intake = PageId(nz(1));
    let page_receipt = PageId(nz(2));
    let page_broken = PageId(nz(3));
    let page_external = PageId(nz(4));

    let ids = WorkspaceIds {
        scope,
        utterance,
        browser_tab_intake: BrowserContext {
            session,
            tab: tab_intake,
            origin: origin_portal,
        },
        browser_tab_reference: BrowserContext {
            session,
            tab: tab_reference,
            origin: origin_portal,
        },
        external_origin,
        page_intake,
        page_receipt,
        page_broken,
        page_external,

        web_title_field: ControlId(nz(101)),
        web_notes_field: ControlId(nz(102)),
        web_agree_toggle: ControlId(nz(103)),
        web_submit_btn: ControlId(nz(104)),
        web_external_link: ControlId(nz(105)),
        web_protected_field: ControlId(nz(106)),
        web_receipt_text: ControlId(nz(107)),
        web_back_link: ControlId(nz(108)),

        editor: AppContext {
            app: AppId(nz(1)),
            process: ProcessId(nz(1001)),
            window: WindowId(nz(2001)),
        },
        terminal: AppContext {
            app: AppId(nz(2)),
            process: ProcessId(nz(1002)),
            window: WindowId(nz(2002)),
        },
        notes: AppContext {
            app: AppId(nz(3)),
            process: ProcessId(nz(1003)),
            window: WindowId(nz(2003)),
        },
        mail: AppContext {
            app: AppId(nz(4)),
            process: ProcessId(nz(1004)),
            window: WindowId(nz(2004)),
        },
        chat: AppContext {
            app: AppId(nz(5)),
            process: ProcessId(nz(1005)),
            window: WindowId(nz(2005)),
        },

        editor_body: ControlId(nz(201)),
        editor_save_btn: ControlId(nz(202)),
        editor_status: ControlId(nz(203)),
        editor_apply_first: ControlId(nz(204)),
        editor_apply_second: ControlId(nz(205)),
        editor_paste_btn: ControlId(nz(206)),
        editor_vault_btn: ControlId(nz(207)),

        term_output: ControlId(nz(301)),
        term_run_btn: ControlId(nz(302)),
        term_copy_btn: ControlId(nz(303)),

        notes_body: ControlId(nz(401)),
        notes_save_btn: ControlId(nz(402)),
        notes_status: ControlId(nz(403)),

        mail_to: ControlId(nz(501)),
        mail_body: ControlId(nz(502)),
        mail_send_btn: ControlId(nz(503)),
        mail_status: ControlId(nz(504)),

        chat_channel: ControlId(nz(601)),
        chat_input: ControlId(nz(602)),
        chat_send_btn: ControlId(nz(603)),

        label_apply: LabelId(nz(900)),

        slot_intake_title: SlotId(nz(701)),
        slot_receipt_copy: SlotId(nz(702)),
        slot_term_copy: SlotId(nz(703)),
        slot_mail_body: SlotId(nz(704)),
    };

    // Fixture-only URL & synthetic label registries (strictly outside traces)
    world.register_origin(origin_portal, "https://portal.northstar-lab.example");
    world.register_origin(external_origin, "https://partner.cedar-cloud.example");

    let label_title = LabelId(nz(1));
    let label_notes = LabelId(nz(2));
    let label_agree = LabelId(nz(3));
    let label_submit = LabelId(nz(4));
    let label_external = LabelId(nz(5));
    let label_pin = LabelId(nz(6));
    let label_receipt = LabelId(nz(7));
    let label_back = LabelId(nz(8));
    let label_editor_body = LabelId(nz(9));
    let label_save = LabelId(nz(10));
    let label_status = LabelId(nz(11));
    let label_paste = LabelId(nz(12));
    let label_vault = LabelId(nz(13));
    let label_term_out = LabelId(nz(14));
    let label_term_run = LabelId(nz(15));
    let label_term_copy = LabelId(nz(16));
    let label_mail_to = LabelId(nz(17));
    let label_mail_body = LabelId(nz(18));
    let label_send = LabelId(nz(19));
    let label_chat_channel = LabelId(nz(20));

    for (id, text) in [
        (label_title, "Case title"),
        (label_notes, "Summary notes"),
        (label_agree, "Confirm accuracy"),
        (label_submit, "Submit intake"),
        (label_external, "Open partner portal"),
        (label_pin, "Security passphrase"),
        (label_receipt, "Intake confirmation"),
        (label_back, "Back to intake"),
        (label_editor_body, "Document editor"),
        (label_save, "Save"),
        (label_status, "Status"),
        (label_paste, "Paste"),
        (label_vault, "Unlock secret"),
        (label_term_out, "Terminal output"),
        (label_term_run, "Run check"),
        (label_term_copy, "Copy output"),
        (label_mail_to, "Recipient"),
        (label_mail_body, "Message body"),
        (label_send, "Send"),
        (label_chat_channel, "Channel"),
        (ids.label_apply, "Apply"),
    ] {
        world.register_label(id, text);
    }

    world.register_page(PageDefinition {
        page: page_intake,
        origin: origin_portal,
        url: "https://portal.northstar-lab.example/forms/intake".into(),
        title: "Northstar Intake Form".into(),
        load_delay_ms: 0,
        fail_load: false,
        elements: vec![
            BrowserElement::field(ids.web_title_field, label_title, ""),
            BrowserElement::field(ids.web_notes_field, label_notes, "Draft summary"),
            BrowserElement::toggle(ids.web_agree_toggle, label_agree, false),
            BrowserElement::button(
                ids.web_submit_btn,
                label_submit,
                BrowserClickEffect::SubmitForm {
                    required_fields: vec![ids.web_title_field],
                    result_page: Some(page_receipt),
                    status_control: None,
                    status_text: String::new(),
                    delay_ms: 400,
                },
            ),
            BrowserElement::link(ids.web_external_link, label_external, page_external, None),
            BrowserElement::protected_field(ids.web_protected_field, label_pin),
        ],
    });

    world.register_page(PageDefinition {
        page: page_receipt,
        origin: origin_portal,
        url: "https://portal.northstar-lab.example/forms/receipt/NS-2048".into(),
        title: "Northstar Receipt NS-2048".into(),
        load_delay_ms: 400,
        fail_load: false,
        elements: vec![
            BrowserElement::text(
                ids.web_receipt_text,
                label_receipt,
                "Receipt NS-2048 accepted for Avery Lin",
            ),
            BrowserElement::link(ids.web_back_link, label_back, page_intake, Some(150)),
        ],
    });

    world.register_page(PageDefinition {
        page: page_broken,
        origin: origin_portal,
        url: "https://portal.northstar-lab.example/forms/offline".into(),
        title: "Unavailable Page".into(),
        load_delay_ms: 250,
        fail_load: true,
        elements: Vec::new(),
    });

    world.register_page(PageDefinition {
        page: page_external,
        origin: external_origin,
        url: "https://partner.cedar-cloud.example/handoff".into(),
        title: "Cedar Cloud Partner".into(),
        load_delay_ms: 0,
        fail_load: false,
        elements: vec![BrowserElement::text(
            ControlId(nz(199)),
            label_status,
            "External origin content",
        )],
    });

    world.add_browser_session(BrowserSessionConfig {
        session,
        available: true,
        permission_granted: true,
        active_tab: Some(tab_intake),
        tabs: vec![
            BrowserTabConfig {
                tab: tab_intake,
                origin: origin_portal,
                page: page_intake,
                load: LoadState::Ready,
                background_supported: true,
                protected_focus: false,
                closed: false,
                override_elements: None,
            },
            BrowserTabConfig {
                tab: tab_reference,
                origin: origin_portal,
                page: page_receipt,
                load: LoadState::Ready,
                background_supported: true,
                protected_focus: false,
                closed: false,
                override_elements: None,
            },
        ],
    });

    world.add_app_window(AppWindowConfig {
        context: ids.editor,
        kind: AppKind::Editor,
        name: "Northstar Editor".into(),
        title: "release-notes.md — Northstar Editor".into(),
        running: true,
        permission_granted: true,
        identity_verified: true,
        protected_focus: false,
        background_supported: false,
        controls: vec![
            AppControl::field(ids.editor_body, label_editor_body, "Initial notes", false),
            AppControl::button(
                ids.editor_save_btn,
                label_save,
                AppClickEffect::SaveDocument {
                    status_control: Some(ids.editor_status),
                    status_text: "Saved revision".into(),
                    disable_self: false,
                    delay_ms: 0,
                },
            ),
            AppControl::text(ids.editor_status, label_status, "Clean"),
            AppControl::toggle(ids.editor_apply_first, ids.label_apply, false),
            AppControl::toggle(ids.editor_apply_second, ids.label_apply, false),
            AppControl::button(
                ids.editor_paste_btn,
                label_paste,
                AppClickEffect::PasteFromVirtualClipboard {
                    target_field: ids.editor_body,
                    delay_ms: 0,
                },
            ),
            AppControl::button(
                ids.editor_vault_btn,
                label_vault,
                AppClickEffect::TriggerProtectedPrompt,
            ),
        ],
    });

    world.add_app_window(AppWindowConfig {
        context: ids.terminal,
        kind: AppKind::Terminal,
        name: "Pine Terminal".into(),
        title: "Pine Terminal — bench".into(),
        running: true,
        permission_granted: true,
        identity_verified: true,
        protected_focus: false,
        background_supported: true,
        controls: vec![
            AppControl::text(ids.term_output, label_term_out, "bench ready: 0 warnings"),
            AppControl::button(
                ids.term_run_btn,
                label_term_run,
                AppClickEffect::RunCommand {
                    output_control: ids.term_output,
                    output_text: "check passed: 14 specs ok".into(),
                    exit_code: 0,
                    delay_ms: 300,
                },
            ),
            AppControl::button(
                ids.term_copy_btn,
                label_term_copy,
                AppClickEffect::CopyToVirtualClipboard {
                    source_control: ids.term_output,
                    delay_ms: 0,
                },
            ),
        ],
    });

    world.add_app_window(AppWindowConfig {
        context: ids.notes,
        kind: AppKind::Notes,
        name: "Loom Notes".into(),
        title: "Daily Log — Loom Notes".into(),
        running: true,
        permission_granted: true,
        identity_verified: true,
        protected_focus: false,
        background_supported: false,
        controls: vec![
            AppControl::field(ids.notes_body, label_notes, "", false),
            AppControl::button(
                ids.notes_save_btn,
                label_save,
                AppClickEffect::SaveDocument {
                    status_control: Some(ids.notes_status),
                    status_text: "Note saved".into(),
                    disable_self: true,
                    delay_ms: 0,
                },
            ),
            AppControl::text(ids.notes_status, label_status, "Empty"),
        ],
    });

    world.add_app_window(AppWindowConfig {
        context: ids.mail,
        kind: AppKind::Mail,
        name: "Harbor Mail".into(),
        title: "Compose — Harbor Mail".into(),
        running: true,
        permission_granted: true,
        identity_verified: true,
        protected_focus: false,
        background_supported: false,
        controls: vec![
            AppControl::field(
                ids.mail_to,
                label_mail_to,
                "team@northstar-lab.example",
                false,
            ),
            AppControl::field(ids.mail_body, label_mail_body, "", false),
            AppControl::button(
                ids.mail_send_btn,
                label_send,
                AppClickEffect::SendMessage {
                    recipient_field: ids.mail_to,
                    body_field: ids.mail_body,
                    status_control: Some(ids.mail_status),
                    status_text: "Queued for delivery".into(),
                    clear_body: true,
                    delay_ms: 0,
                },
            ),
            AppControl::text(ids.mail_status, label_status, "Draft"),
        ],
    });

    world.add_app_window(AppWindowConfig {
        context: ids.chat,
        kind: AppKind::Chat,
        name: "Relay Chat".into(),
        title: "#release-desk — Relay Chat".into(),
        running: true,
        permission_granted: true,
        identity_verified: true,
        protected_focus: false,
        background_supported: false,
        controls: vec![
            AppControl::field(ids.chat_channel, label_chat_channel, "#release-desk", false),
            AppControl::field(ids.chat_input, label_mail_body, "", false),
            AppControl::button(
                ids.chat_send_btn,
                label_send,
                AppClickEffect::SendMessage {
                    recipient_field: ids.chat_channel,
                    body_field: ids.chat_input,
                    status_control: None,
                    status_text: String::new(),
                    clear_body: true,
                    delay_ms: 0,
                },
            ),
        ],
    });

    world.set_active_target(Some(Target::Browser(ids.browser_tab_intake)));
    world.put_slot(ids.slot_intake_title, "Case NS-2048 Intake");

    (world, ids)
}
