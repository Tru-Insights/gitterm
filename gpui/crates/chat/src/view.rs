use crate::composer::ComposerRender as _;
mod derived;
mod external;
/// The host validates the current chat checkout before opening its editor.
#[derive(Clone, Debug, PartialEq, Eq, gpui::Action)]
#[action(namespace = native_chat, no_json)]
pub struct OpenCheckout {
    pub path: Option<std::path::PathBuf>,
}

mod attachments;
pub use attachments::{ImageConnection, ImagePreparation, ImageRaster, ImageUpload};
#[path = "copy.rs"]
mod copy;
#[path = "find.rs"]
mod find;
mod keys;
#[path = "review/ui.rs"]
pub(crate) mod review_ui;
mod scroll;
mod subagent;
mod tool_runs;
mod transcript;
pub use scroll::TranscriptScrollerState;
use scroll::TranscriptScrollerState as MessageScrollerState;
#[cfg(test)]
pub(crate) mod perf;
mod visual;
pub use visual::{
    VisualFactory, VisualHost, VisualMessage, VisualPlacement, VisualSurface, visual_link,
};
#[path = "turns.rs"]
mod turns;
use copy::CopyTarget;
use find::TranscriptFind;

use crate::{
    ChatAppearance, ChatIntent,
    adapter::{Presentation, Receipt, ReceiptState, Update},
    cards::CardView,
    events::{Entry, HarnessEvent, Record},
    model::*,
};
use gpui::{
    App, AppContext, Bounds, ClickEvent, ClipboardItem, Context, Entity, EntityInputHandler,
    FocusHandle, Focusable, InteractiveElement, IntoElement, KeyBinding, ParentElement, Render,
    StatefulInteractiveElement, StyleRefinement, Styled, Subscription, Task, TitlebarOptions,
    Transformation, Window, WindowBounds, WindowOptions, actions, base::TextSelection, div,
    prelude::FluentBuilder, px, radians, rgb, size, svg,
};
use gpui_component::{
    Disableable, Root, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    collapsible::Collapsible,
    input::{
        Copy as InputCopy, Enter as InputEnter, Escape as InputEscape, IndentInline, Input,
        InputEvent, InputState, MoveDown, MoveUp, TextareaState,
    },
    menu::{ContextMenuExt, PopupMenuItem},
    text::{RangeHighlight, SelectionFormat, TextView, TextViewMotion, TextViewState},
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    hash::{Hash, Hasher},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

actions!(
    native_chat,
    [
        Find,
        NextMatch,
        PreviousMatch,
        CloseFind,
        CopyPlain,
        CopyMarkdown,
        SubmitPrompt,
        Newline,
        SlashNext,
        SlashPrevious,
        FillSlash,
        SubmitSlash,
        CloseSlash,
        CycleMode,
        SubmitReview,
        ScrollLineUp,
        ScrollLineDown,
        ScrollPageUp,
        ScrollPageDown,
        ScrollTop,
        ScrollEnd
    ]
);

pub type IntentCallback = Rc<dyn Fn(ChatIntent, &mut App) -> Receipt>;
type RowAction = Rc<dyn Fn(crate::interactions::TranscriptAction, &mut App)>;
type TurnToggle = Rc<dyn Fn(u64, &mut App)>;

pub fn run(records: Vec<Record>) {
    let live = std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--chat-live");
    gpui_kit::application().run(move |cx| {
        gpui_kit::init(cx);
        gpui_component::Theme::change(gpui_component::ThemeMode::Dark, None, cx);
        init(cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1100.), px(850.)),
                    cx,
                ))),
                titlebar: Some(TitlebarOptions {
                    title: Some("GitTerm · Native chat fixture".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                let chat = cx.new(|cx| {
                    let mut view = ChatView::new(records, window, cx);
                    if live {
                        view.set_intent_callback(
                            Rc::new(|intent, _| {
                                eprintln!("ChatIntent: {intent:?}");
                                Receipt::rejected("Fixture demo has no runtime")
                            }),
                            cx,
                        );
                        view.set_read_only(None, cx);
                        view.start_replay(&ClickEvent::default(), window, cx);
                    }
                    view
                });
                cx.new(|cx| Root::new(chat, window, cx))
            },
        )
        .expect("open native chat fixture viewer");
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        cx.activate(true);
    });
}

/// Register chat shortcuts, scoped to the focused NativeChat subtree.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-f", Find, Some("NativeChat")),
        KeyBinding::new("cmd-g", NextMatch, Some("NativeChat")),
        KeyBinding::new("cmd-shift-g", PreviousMatch, Some("NativeChat")),
        KeyBinding::new("escape", CloseFind, Some("NativeChat")),
        KeyBinding::new("cmd-c", CopyPlain, Some("NativeChat")),
        KeyBinding::new("cmd-shift-c", CopyMarkdown, Some("NativeChat")),
        // A browser scrolls the focused scroll box with these keys. Space is
        // left out: bound here it would also swallow typing in the inputs.
        KeyBinding::new("up", ScrollLineUp, Some("NativeChat")),
        KeyBinding::new("down", ScrollLineDown, Some("NativeChat")),
        KeyBinding::new("pageup", ScrollPageUp, Some("NativeChat")),
        KeyBinding::new("pagedown", ScrollPageDown, Some("NativeChat")),
        KeyBinding::new("home", ScrollTop, Some("NativeChat")),
        KeyBinding::new("end", ScrollEnd, Some("NativeChat")),
        KeyBinding::new("cmd-up", ScrollTop, Some("NativeChat")),
        KeyBinding::new("cmd-down", ScrollEnd, Some("NativeChat")),
    ]);
}

/// Owns the document model and retained selection/fold state independently of list layout.
/// Rich-text state is initialized only for visited rows; it is not the event source of truth.
pub struct ChatView {
    appearance: ChatAppearance,
    width: gitterm_core::settings::ChatWidth,
    records: Arc<Vec<Record>>,
    history_start: usize,
    imported_offer: crate::imported::ImportedOffer,
    flashed_row: Option<u64>,
    flash_timer: Option<Task<()>>,
    preview: bool,
    launch_settings: std::rc::Rc<std::cell::RefCell<crate::composer::LaunchSettings>>,
    composer: Entity<TextareaState>,
    composer_state: crate::composer::ComposerState,
    fresh_start: Option<gitterm_core::chat::types::FreshStartView>,
    pub(crate) review: review_ui::ReviewComposer,
    slash_scroll: gpui::ScrollHandle,
    roster: Vec<roster::RosterEntry>,
    roster_clocks: HashMap<String, Entity<roster::Clock>>,
    roster_open: bool,
    roster_archive_count: usize,
    roster_scroll: gpui::ScrollHandle,
    transcript_surface: Entity<TranscriptSurface>,
    visual_placements: visual::VisualPlacements,
    external_runs_visible: bool,
    external_runs: std::collections::BTreeMap<String, gitterm_core::chat::external::RunView>,
    roster_hidden: HashSet<String>,
    activity_tick: Option<Task<()>>,
    timed_cards: Vec<(usize, String)>,
    /// Raw fixture ingress only; live projection is always supplied by the owner.
    fixture_composer: gitterm_core::chat::state::State,
    /// The live state seen before the session was ready, so a pre-start pick can
    /// re-project the chips at once. Dropped once the session is ready.
    shadow: Option<gitterm_core::chat::state::State>,
    checkout_source: Option<crate::composer::CheckoutSource>,
    remote_checkout: Option<(String, String)>,
    dismiss_gate: Option<crate::interactions::DismissGate>,
    delegation_actions_live: bool,
    callback: Option<IntentCallback>,
    images: Vec<gitterm_core::chat::types::ImageAttachment>,
    image_previews: Vec<Option<Arc<gpui::RenderImage>>>,
    image_queue: VecDeque<attachments::Source>,
    preparing_image: Option<Task<()>>,
    submission: Option<Receipt>,
    control_receipt: Option<Receipt>,
    projection_runtime: Option<gitterm_core::chat::state::RuntimeStamp>,
    submitted_draft: Option<gitterm_core::chat::types::UserPrompt>,
    read_only_reason: Option<String>,
    submission_unavailable: Option<String>,
    turn_running: bool,
    new_messages: bool,
    cards: HashMap<u64, Entity<CardView>>,
    /// Row views by recency, each with the frame that last drew it.
    recent_rows: VecDeque<(usize, u64)>,
    /// Counts `render` calls, so eviction knows which rows this frame drew.
    frame: u64,
    folded: HashMap<u64, bool>,
    /// Worker disclosure belongs to its delegation, not a positional row ID.
    worker_open: Rc<RefCell<HashMap<String, bool>>>,
    retained_edit_expansion: HashMap<u64, HashSet<usize>>,
    /// Iced's `card.selected`, kept while a card's row view is evicted.
    retained_finding_selection: HashMap<u64, HashSet<String>>,
    /// The checkout's HEAD for the cards' "branch has moved" banner.
    checkout_head: Option<String>,
    folded_turns: HashSet<u64>,
    open_runs: HashSet<u64>,
    open_work: HashSet<u64>,
    /// Rows whose nested subagent block is open, kept while a row view is evicted.
    open_subs: HashSet<u64>,
    /// Completed turns whose live runs are gone (Iced's `unwrapLiveRun`).
    completed_seen: usize,
    model: ChatModel,
    derived: derived::Cache,
    row_views: Vec<Option<Entity<RowView>>>,
    scroller: Entity<MessageScrollerState>,
    find_input: Entity<InputState>,
    find: TranscriptFind,
    find_open: bool,
    selection_copied: Option<Task<()>>,
    focus: FocusHandle,
    replay: Option<Task<()>>,
    replay_position: usize,
    /// The visual reply shown over the chat, as Iced's `.html-render.expanded`.
    expanded_visual: Option<Entity<visual::VisualReply>>,
    _subscriptions: Vec<Subscription>,
}
impl gpui::EventEmitter<roster::RosterOutcome> for ChatView {}
impl gpui::EventEmitter<crate::review::ReviewOutcome> for ChatView {}
impl gpui::EventEmitter<crate::events::ComposerEvent> for ChatView {}
impl gpui::EventEmitter<crate::interactions::TranscriptAction> for ChatView {}

struct TranscriptChanged;
impl gpui::EventEmitter<TranscriptChanged> for ChatView {}

impl ChatView {
    /// Composer changes redraw the footer only. Every transcript-affecting
    /// update explicitly publishes here, including folds, find, and typography.
    fn notify_transcript(cx: &mut Context<Self>) {
        cx.notify();
        cx.emit(TranscriptChanged);
    }

    pub fn new(records: Vec<Record>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let owner = cx.weak_entity();
        let transcript_surface = cx.new(|_| TranscriptSurface(owner));
        let model = ChatModel::from_records(&records);
        let scroller = cx.new(|cx| MessageScrollerState::new(model.rows.len(), cx));
        let find_input = cx.new(|cx| InputState::new(window, cx).placeholder("Find in chat"));
        let mut subscriptions = vec![cx.subscribe_in(
            &find_input,
            window,
            |this, input, event, window, cx| match event {
                InputEvent::Change => {
                    this.change_find(input.read(cx).value().to_string(), window, cx)
                }
                InputEvent::PressEnter { shift, .. } => this.navigate(*shift, window, cx),
                _ => {}
            },
        )];
        let composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 8)
                .submit_on_enter(true)
                .placeholder(crate::composer::ComposerState::default().placeholder(false))
        });
        subscriptions.push(
            cx.subscribe_in(&composer, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.composer_state.slash_index = 0;
                    this.composer_state.slash_dismissed = false;
                }
                if matches!(event, InputEvent::PressEnter { shift: false, .. }) {
                    this.send(window, cx);
                }
                cx.notify();
            }),
        );
        let turn_running = records.iter().fold(false, |running, record| {
            running_after(&record.entry, running)
        });
        subscriptions.push(cx.observe(&scroller, |this, _, cx| {
            if this.scroller.read(cx).is_following_tail() {
                this.new_messages = false;
            }
            Self::notify_transcript(cx);
        }));
        subscriptions.push(
            cx.subscribe(&cx.entity(), |view, _, _: &TranscriptChanged, cx| {
                view.transcript_surface.update(cx, |_, cx| cx.notify());
            }),
        );
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let mut fixture_composer = gitterm_core::chat::state::State::default();
        for record in &records {
            if let Entry::Harness(event) = &record.entry {
                fixture_composer.reduce(gitterm_core::chat::state::Intent::Event(
                    gitterm_core::chat::state::AgentEvent::Harness(event.clone()),
                ));
                fixture_composer.reduce(gitterm_core::chat::state::Intent::Record {
                    event: gitterm_core::chat::state::AgentEvent::Harness(event.clone()),
                    now_ms: None,
                });
                if matches!(event, HarnessEvent::Ready { .. }) {
                    if let HarnessEvent::Ready {
                        permission_mode: Some(mode),
                        ..
                    } = event
                    {
                        fixture_composer.acknowledged.mode = Some(mode.clone());
                    }
                    fixture_composer.conversation =
                        vec![gitterm_core::chat::state::AgentEvent::Harness(
                            event.clone(),
                        )];
                }
            }
        }
        let mut composer_state = crate::composer::ComposerState::default();
        composer_state.project(&fixture_composer, None);
        composer_state.activity_replayed = true;
        let derived = derived::Cache::default();
        let history_start = derived.get(&model).initial_start();
        let mut this = Self {
            appearance: ChatAppearance::default(),
            width: Default::default(),
            imported_offer: records
                .iter()
                .rev()
                .find_map(|record| {
                    if let Entry::ImportedOffer(offer) = &record.entry {
                        Some(offer.clone())
                    } else {
                        None
                    }
                })
                .unwrap_or_default(),
            history_start,
            flashed_row: None,
            flash_timer: None,
            records: Arc::new(records),
            preview: false,
            launch_settings: Default::default(),
            composer,
            composer_state,
            fresh_start: None,
            review: review_ui::ReviewComposer::new(window, cx),
            slash_scroll: gpui::ScrollHandle::new(),
            roster: vec![],
            roster_clocks: HashMap::new(),
            roster_open: false,
            roster_archive_count: 0,
            roster_scroll: gpui::ScrollHandle::new(),
            transcript_surface,
            visual_placements: Default::default(),
            external_runs: Default::default(),
            external_runs_visible: true,
            roster_hidden: HashSet::new(),
            activity_tick: None,
            timed_cards: Vec::new(),
            fixture_composer,
            shadow: None,
            checkout_source: None,
            remote_checkout: None,
            dismiss_gate: None,
            delegation_actions_live: false,
            callback: None,
            images: vec![],
            image_previews: vec![],
            image_queue: VecDeque::new(),
            preparing_image: None,
            submission: None,
            control_receipt: None,
            projection_runtime: None,
            submitted_draft: None,
            read_only_reason: Some("Recorded fixture · read-only".into()),
            submission_unavailable: None,
            turn_running,
            new_messages: false,
            cards: HashMap::new(),
            expanded_visual: None,
            recent_rows: VecDeque::new(),
            frame: 0,
            folded: HashMap::new(),
            worker_open: Rc::default(),
            retained_edit_expansion: HashMap::new(),
            retained_finding_selection: HashMap::new(),
            checkout_head: None,
            folded_turns: HashSet::new(),
            open_runs: HashSet::new(),
            open_work: HashSet::new(),
            open_subs: HashSet::new(),
            completed_seen: model.completed_turns.len(),
            row_views: vec![None; model.rows.len()],
            model,
            derived,
            scroller,
            find_input,
            find: TranscriptFind::default(),
            find_open: false,
            selection_copied: None,
            focus,
            replay: None,
            replay_position: 0,
            _subscriptions: subscriptions,
        };
        this.refresh_external_roster();
        this.sync_card_and_activity_clocks(cx);
        this.open_folds_for_attention();
        this
    }
    /// Change the native column without discarding folds, drafts or selection.
    pub fn set_width(&mut self, width: gitterm_core::settings::ChatWidth, cx: &mut Context<Self>) {
        if self.width != width {
            self.width = width;
            let width = self.column_width().map(|width| width - 28.);
            for row in self.row_views.iter().flatten() {
                row.update(cx, |row, cx| {
                    row.column_width = width;
                    cx.notify();
                });
            }
            self.scroller.update(cx, |state, cx| {
                state.remeasure_items(0..self.model.rows.len(), cx)
            });
            Self::notify_transcript(cx);
        }
    }

    /// Iced fixes the document root at 14px, independently of the chat font.
    fn column_width(&self) -> Option<f32> {
        use gitterm_core::settings::ChatWidth;
        match self.width {
            ChatWidth::Narrow => Some(46. * 14. + 28.),
            ChatWidth::Medium => Some(60. * 14. + 28.),
            ChatWidth::Wide => Some(72. * 14. + 28.),
            ChatWidth::Full => None,
        }
    }

    /// Apply host settings to retained rows without discarding folds, drafts or selection.
    pub fn set_appearance(&mut self, appearance: ChatAppearance, cx: &mut Context<Self>) {
        let appearance = appearance.normalized();
        if self.appearance == appearance {
            return;
        }
        self.appearance = appearance;
        for row in self.row_views.iter().flatten() {
            row.update(cx, |row, cx| {
                row.appearance = appearance;
                cx.notify();
            });
        }
        self.scroller.update(cx, |state, cx| {
            state.remeasure_items(0..self.model.rows.len(), cx);
        });
        if let Some(saved) = &self.find.saved_scroller {
            saved.update(cx, |state, cx| {
                state.remeasure_items(0..self.model.rows.len(), cx);
            });
        }
        Self::notify_transcript(cx);
    }

    /// Supply the chat's worker/task roster without giving the view runtime ownership.
    pub fn set_roster(&mut self, rows: Vec<roster::RosterEntry>, cx: &mut Context<Self>) {
        if self
            .roster
            .iter()
            .filter(|row| !row.id.starts_with("cx:") && !row.id.starts_with("sub:"))
            .map(|row| {
                let mut row = row.clone();
                row.sequence = 0;
                row
            })
            .eq(rows.iter().cloned())
        {
            return;
        }
        self.roster = rows;
        self.refresh_external_roster();
        if roster::visible_counts(&self.roster, &self.roster_hidden, crate::composer::now_ms())
            .total()
            == 0
        {
            self.roster_open = false;
            self.roster_clocks.clear();
        }
        self.sync_card_and_activity_clocks(cx);
        Self::notify_transcript(cx);
    }

    pub fn set_roster_archive_count(&mut self, count: usize, cx: &mut Context<Self>) {
        if self.roster_archive_count != count {
            self.roster_archive_count = count;
            cx.notify();
        }
    }

    pub fn set_delegations(
        &mut self,
        mut cards: Vec<crate::delegation::DelegationCard>,
        cx: &mut Context<Self>,
    ) {
        for card in &mut cards {
            card.checkout_head = self.checkout_head.clone();
        }
        if self.model.delegations_match(&cards) {
            self.model.finish_delegation_roster();
            return;
        }
        let count = self.model.rows.len();
        let following = self.scroller.read(cx).is_following_tail();
        // Registry order is newest-first; equal-time cards keep appearance order.
        let cards = cards.into_iter().rev().collect();
        let changed = self.model.upsert_delegations(cards);
        self.model.finish_delegation_roster();
        if !changed.is_empty() {
            self.refresh_rows(count, following, changed, cx);
        }
    }

    /// Iced's `__setDelegationHead`: the chat checkout's HEAD, which a
    /// review card compares with the commit it reviewed.
    pub fn set_checkout_head(&mut self, head: Option<String>, cx: &mut Context<Self>) {
        if self.checkout_head == head {
            return;
        }
        self.checkout_head = head;
        let cards: Vec<_> = self
            .model
            .rows
            .iter()
            .filter_map(|row| row.delegation.clone())
            .collect();
        let count = self.model.rows.len();
        let following = self.scroller.read(cx).is_following_tail();
        let mut changed = Vec::new();
        for mut card in cards {
            card.checkout_head = self.checkout_head.clone();
            changed.extend(self.model.upsert_delegation(card));
        }
        if !changed.is_empty() {
            self.refresh_rows(count, following, changed, cx);
        }
    }

    pub(crate) fn roster_outcome(
        &mut self,
        outcome: roster::RosterOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = match &outcome {
            roster::RosterOutcome::Open { id } | roster::RosterOutcome::Dismiss { id } => id,
            _ => return,
        };
        let now_ms = crate::composer::now_ms();
        if !roster::rows(&self.roster, now_ms)
            .iter()
            .any(|row| &row.id == id)
            || self.roster_hidden.contains(id)
            || roster::exec_parent(id).is_some_and(|parent| self.roster_hidden.contains(parent))
        {
            return;
        }
        match &outcome {
            roster::RosterOutcome::Dismiss { id } => {
                self.dismiss_roster_row(id);
                self.finish_roster_dismissal(cx);
            }
            roster::RosterOutcome::Open { id } => self.reveal_roster(id, window, cx),
            _ => unreachable!(),
        }
        cx.emit(outcome);
        Self::notify_transcript(cx);
    }

    fn dismiss_roster_row(&mut self, id: &str) {
        self.roster_hidden.insert(id.to_owned());
    }

    fn finish_roster_dismissal(&mut self, cx: &mut Context<Self>) {
        if roster::visible_counts(&self.roster, &self.roster_hidden, crate::composer::now_ms())
            .total()
            == 0
        {
            self.roster_open = false;
            self.roster_clocks.clear();
        }
        self.sync_card_and_activity_clocks(cx);
    }

    pub(crate) fn toggle_roster(&mut self, cx: &mut Context<Self>) {
        self.roster_open = !self.roster_open;
        if !self.roster_open {
            self.roster_clocks.clear();
        }
        self.sync_activity_tick(cx);
        cx.notify();
    }

    pub(crate) fn hide_finished_roster(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<_> = roster::hideable_finished(&self.roster, &self.roster_hidden)
            .map(str::to_owned)
            .collect();
        if !ids.is_empty() {
            for id in ids {
                self.dismiss_roster_row(&id);
                cx.emit(roster::RosterOutcome::Dismiss { id });
            }
            self.finish_roster_dismissal(cx);
            Self::notify_transcript(cx);
        }
    }

    /// Iced's `__reviewNote`: a warning note in the transcript saying why an
    /// action was not done.
    pub fn note_warning(&mut self, text: String, cx: &mut Context<Self>) {
        let following = self.scroller.read(cx).is_following_tail();
        let count = self.model.rows.len();
        let changed = self.model.push_warning(&text);
        self.refresh_rows(count, following, changed, cx);
    }

    /// Insert voice input verbatim into this retained composer. A hidden chat
    /// keeps its draft without taking focus from the chat now in front.
    pub fn insert_dictation(
        &mut self,
        text: &str,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer.update(cx, |input, cx| {
            crate::composer::insert_dictation(input, text, focus, window, cx);
        });
        Self::notify_transcript(cx);
    }
    pub fn set_fresh_start(
        &mut self,
        status: gitterm_core::chat::types::FreshStartView,
        cx: &mut Context<Self>,
    ) {
        if self.fresh_start.as_ref() != Some(&status) {
            self.fresh_start = Some(status);
            cx.notify();
        }
    }

    fn fresh_start_action(&mut self, intent: ChatIntent, cx: &mut Context<Self>) {
        if let Some(callback) = self.callback.clone() {
            self.control_receipt = Some(callback(intent, cx));
            cx.notify();
        }
    }

    fn fresh_start_footer(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let status = self.fresh_start.as_ref()?;
        let palette = self.appearance.palette();
        let reason = status
            .disabled_reason
            .clone()
            .or_else(|| self.read_only_reason.clone());
        let button = Button::new("fresh-start")
            .ghost()
            .h_auto()
            .px_1()
            .debug_selector(|| "fresh-start".into())
            .label("Fresh start")
            .disabled(reason.is_some())
            .on_click(
                cx.listener(|view, _, _, cx| view.fresh_start_action(ChatIntent::FreshStart, cx)),
            );
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(3.))
                .text_size(px(self.appearance.size(12.)))
                .text_color(rgb(palette.muted))
                .children(status.available.then(|| {
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(format!("Chat size: {}", status.size()))
                        .child(if let Some(reason) = reason.as_ref() {
                            button.tooltip(reason.clone())
                        } else {
                            button
                        })
                        .children(reason.map(|reason| div().child(reason)))
                }))
                .children(status.notice.clone().map(|notice| div().child(notice)))
                .children(
                    status
                        .unconfirmed
                        .iter()
                        .enumerate()
                        .map(|(index, (id, text))| {
                            let retry = id.clone();
                            let discard = id.clone();
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child("Message delivery not confirmed")
                                .child(text.clone())
                                .child(
                                    div()
                                        .flex()
                                        .gap(px(8.))
                                        .child(
                                            Button::new(("fresh-resend", index))
                                                .ghost()
                                                .label("Send again")
                                                .on_click(cx.listener(move |view, _, _, cx| {
                                                    view.fresh_start_action(
                                                        ChatIntent::ResolveFreshStartPrompt {
                                                            id: retry.clone(),
                                                            resend: true,
                                                        },
                                                        cx,
                                                    )
                                                })),
                                        )
                                        .child(
                                            Button::new(("fresh-discard", index))
                                                .ghost()
                                                .label("Discard")
                                                .on_click(cx.listener(move |view, _, _, cx| {
                                                    view.fresh_start_action(
                                                        ChatIntent::ResolveFreshStartPrompt {
                                                            id: discard.clone(),
                                                            resend: false,
                                                        },
                                                        cx,
                                                    )
                                                })),
                                        ),
                                )
                        }),
                ),
        )
    }

    pub fn set_status_error(&mut self, error: String, cx: &mut Context<Self>) {
        if self.read_only_reason.as_deref() == Some(error.as_str()) {
            return;
        }
        self.composer_state.notice = Some(error);
        Self::notify_transcript(cx);
    }

    fn sync_card_clocks(&mut self) {
        let now = crate::composer::now_ms();
        self.timed_cards = self
            .model
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                let card = row.delegation.as_ref()?;
                let text = card.state_text(now);
                (card.state_class() == "running").then_some((index, text))
            })
            .collect();
    }

    fn sync_card_and_activity_clocks(&mut self, cx: &mut Context<Self>) {
        self.sync_card_clocks();
        self.sync_activity_tick(cx);
    }

    fn sync_activity_tick(&mut self, cx: &mut Context<Self>) {
        let live = self.external_runs_visible
            && (self.composer_state.streaming
                || !self.timed_cards.is_empty()
                || (self.roster_open
                    && self.roster.iter().any(|row| {
                        matches!(
                            row.state,
                            roster::WorkerState::Running | roster::WorkerState::Waiting
                        ) && row.started_at_ms.is_some()
                            && !self.roster_hidden.contains(&row.id)
                    })));
        if !live {
            self.activity_tick = None;
        } else if self.activity_tick.is_none() {
            self.activity_tick = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    if this
                        .update(cx, |view, cx| {
                            view.tick_activity(crate::composer::now_ms(), cx);
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
    }

    fn tick_activity(&mut self, now: u64, cx: &mut Context<Self>) {
        // One batch coalesces rows into one window frame on the existing phase.
        for clock in self.roster_clocks.values() {
            clock.update(cx, |clock, cx| clock.tick(now, cx));
        }
        let mut card_changed = false;
        for (index, previous) in &mut self.timed_cards {
            if let Some(card) = self
                .model
                .rows
                .get(*index)
                .and_then(|row| row.delegation.as_ref())
            {
                let text = card.state_text(now);
                if text != *previous {
                    *previous = text;
                    card_changed = true;
                }
            }
        }
        if self.composer_state.streaming || card_changed {
            Self::notify_transcript(cx);
        }
    }

    /// Retain the embedded session's capability restrictions without extra chrome.
    pub fn set_preview(&mut self, cx: &mut Context<Self>) {
        self.preview = true;
        for card in self.cards.values() {
            card.update(cx, |card, cx| {
                card.preview = true;
                cx.notify();
            });
        }
        Self::notify_transcript(cx);
    }
    /// Live hosts may answer with the provider's offered persistent permission.
    /// This flag controls permission cards only, not delegation/review actions.
    pub fn set_live_permissions(&mut self, cx: &mut Context<Self>) {
        self.preview = false;
        for card in self.cards.values() {
            card.update(cx, |card, cx| {
                card.preview = false;
                cx.notify();
            });
        }
        Self::notify_transcript(cx);
    }
    /// Remote Live permissions are applied by the agent on its own machine.
    pub fn enable_live_permissions(&mut self, cx: &mut Context<Self>) {
        self.preview = false;
        for card in self.cards.values() {
            card.update(cx, |card, cx| {
                card.preview = false;
                cx.notify();
            });
        }
    }
    /// Enable choosing the launch configuration before the first live turn.
    /// Card, resume and persistence fences remain those set by `set_preview`.
    pub fn set_live_prelaunch(&mut self, cx: &mut Context<Self>) {
        self.set_live_launch_settings(&Default::default(), cx);
    }
    /// Install the saved choices before enabling Send, including before a redraw.
    pub fn set_live_launch_settings(
        &mut self,
        settings: &crate::composer::LaunchSettings,
        cx: &mut Context<Self>,
    ) {
        self.shadow = None;
        self.fixture_composer.acknowledged = gitterm_core::chat::state::AcknowledgedSettings {
            model: Some(settings.model.clone()),
            mode: Some(settings.permission_mode.clone()),
            effort: Some(gitterm_core::chat::state::ConfirmedEffort {
                effort: settings.effort.clone(),
                applied: None,
            }),
        };
        self.reproject();
        self.set_read_only(None, cx);
    }
    /// A separate value cell lets a host read settings from inside the send
    /// callback, while GPUI still has this view borrowed for the key event.
    pub fn launch_settings_handle(
        &self,
    ) -> std::rc::Rc<std::cell::RefCell<crate::composer::LaunchSettings>> {
        self.launch_settings.clone()
    }
    pub fn set_guidelines_status(&mut self, applied: bool, cx: &mut Context<Self>) {
        self.composer_state.guidelines_status = Some(applied);
        Self::notify_transcript(cx);
    }
    /// Install the app-owned delivery seam. No session/harness is started by the view.
    pub fn set_intent_callback(&mut self, callback: IntentCallback, cx: &mut Context<Self>) {
        self.callback = Some(callback);
        for card in self.cards.values() {
            card.update(cx, |card, cx| card.set_callback(self.callback.clone(), cx));
        }
        self.sync_queued(cx);
        Self::notify_transcript(cx);
    }
    pub fn set_read_only(&mut self, reason: Option<String>, cx: &mut Context<Self>) {
        self.read_only_reason = reason;
        if self.read_only_reason.is_some() {
            self.composer_state.picker = None;
            self.image_queue.clear();
            self.preparing_image = None;
        }
        self.composer.update(cx, |input, cx| {
            input.set_disabled(self.read_only_reason.is_some(), cx)
        });
        for row in &self.model.rows {
            if let Some(card) = self.cards.get(&row.id) {
                card.update(cx, |card, cx| {
                    card.sync(row.clone(), self.read_only_reason.is_some(), cx)
                });
            }
        }
        self.sync_queued(cx);
        Self::notify_transcript(cx);
    }
    /// Saved tab settings fill gaps in history; recorded acknowledgements win.
    /// This is display state only and grants no runtime or picker authority.
    pub fn set_history_config(
        &mut self,
        config: &gitterm_core::chat::types::AgentBackendConfig,
        cx: &mut Context<Self>,
    ) {
        self.composer_state.backend = Some(config.backend());
        let acknowledged = &mut self.fixture_composer.acknowledged;
        if acknowledged.model.is_none() {
            acknowledged.model = config
                .chat_model()
                .filter(|m| !m.is_empty())
                .map(str::to_owned);
        }
        if acknowledged.effort.is_none() {
            acknowledged.effort = Some(gitterm_core::chat::state::ConfirmedEffort {
                effort: config.chat_effort().map(str::to_owned),
                applied: None,
            });
        }
        if acknowledged.mode.is_none() {
            use gitterm_core::chat::types::AgentBackendConfig;
            acknowledged.mode = match config {
                AgentBackendConfig::Claude {
                    permission_mode, ..
                } => Some(permission_mode.as_deref().unwrap_or("default").into()),
                AgentBackendConfig::Acp { agent, mode, .. } => {
                    Some(mode.as_deref().unwrap_or(agent.default_mode()).into())
                }
                AgentBackendConfig::Pi { .. } => None,
            };
        }
        self.composer_state.project(&self.fixture_composer, None);
        Self::notify_transcript(cx);
    }
    /// Replace externally prepared image payloads; native ingress also supplies thumbnails.
    pub fn set_images(
        &mut self,
        images: Vec<gitterm_core::chat::types::ImageAttachment>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        gitterm_core::chat::types::validate_images(&images)?;
        self.image_previews = vec![None; images.len()];
        self.images = images;
        Self::notify_transcript(cx);
        Ok(())
    }
    pub fn set_backend(
        &mut self,
        backend: gitterm_core::chat::types::AgentBackend,
        cx: &mut Context<Self>,
    ) {
        self.composer_state.backend = Some(backend);
        // Notes name the harness. A transcript built from saved records
        // before the backend was known is rebuilt with it (same rows).
        if self.model.backend != Some(backend) {
            self.model.backend = Some(backend);
            if self.projection_runtime.is_none() && self.replay.is_none() {
                let rebuilt = ChatModel::from_records_for(&self.records, Some(backend));
                if rebuilt.rows.len() == self.model.rows.len() {
                    let live = self.model.live;
                    self.model = rebuilt;
                    self.model.live = live;
                    self.derived = derived::Cache::default();
                    for (index, view) in self.row_views.iter().enumerate() {
                        if let Some(view) = view {
                            let row = self.model.rows[index].clone();
                            view.update(cx, |view, cx| view.set_row(row, cx));
                        }
                    }
                }
            }
        }
        if backend != gitterm_core::chat::types::AgentBackend::Claude {
            self.review.open = false;
        }
        self.sync_queued(cx);
        Self::notify_transcript(cx);
    }
    /// Picks made before the session is ready are held and sent when it starts.
    fn settings_enabled(&self) -> bool {
        self.read_only_reason.is_none() && self.callback.is_some()
    }
    pub fn set_remote_checkout(&mut self, machine: String, path: String) {
        self.remote_checkout = Some((machine, path));
        self.project_remote_checkout();
    }
    fn project_remote_checkout(&mut self) {
        if let Some((machine, path)) = &self.remote_checkout {
            self.composer_state.checkout_path = Some(path.clone());
            self.composer_state.checkout_locked = Some(format!(
                "This chat runs on {machine} in the workspace's directory"
            ));
            self.composer_state.checkout_choices.clear();
        }
    }
    pub fn set_checkout(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        self.fixture_composer.checkout = Some(path.clone());
        if let Some(state) = &mut self.shadow {
            state.checkout = Some(path);
        }
        self.composer_state.checkout_notice = None;
        self.reproject();
        Self::notify_transcript(cx);
    }
    /// The host's source for the checkout menu, asked again whenever it opens.
    pub fn set_checkout_source(
        &mut self,
        source: crate::composer::CheckoutSource,
        cx: &mut Context<Self>,
    ) {
        self.checkout_source = Some(source);
        Self::notify_transcript(cx);
    }
    /// Live card actions are executed by the owning task host. Preview and
    /// fixture views retain their existing notices.
    pub fn enable_delegation_actions(&mut self, cx: &mut Context<Self>) {
        self.delegation_actions_live = true;
        Self::notify_transcript(cx);
    }
    /// The host's gate for delegation card dismissals.
    pub fn set_dismiss_gate(
        &mut self,
        gate: crate::interactions::DismissGate,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_gate = Some(gate);
        Self::notify_transcript(cx);
    }
    fn reproject(&mut self) {
        let state = self.shadow.as_ref().unwrap_or(&self.fixture_composer);
        self.composer_state.project(state, None);
        *self.launch_settings.borrow_mut() = self.composer_state.launch_settings();
    }
    /// Send the next pre-start pick once the session is ready. Deferred, because
    /// the host may be mid-update when it presents the ready state.
    fn schedule_prestart(&mut self, cx: &mut Context<Self>) {
        if self.composer_state.commands_ready
            && !self.composer_state.prestart.is_empty()
            && !self.composer_state.prestart_sent
            && self.composer_state.pending_setting.is_none()
        {
            cx.spawn(async move |this, cx| {
                _ = this.update(cx, |this, cx| this.send_prestart(cx));
            })
            .detach();
        }
    }
    fn send_prestart(&mut self, cx: &mut Context<Self>) {
        use gitterm_core::chat::types::SettingChange as C;
        let state = &mut self.composer_state;
        if !state.commands_ready
            || state.prestart_sent
            || state.pending_setting.is_some()
            || self.read_only_reason.is_some()
        {
            return;
        }
        let confirmed = state.confirmed.clone();
        state.prestart.retain(|change| match change {
            C::Model(value) => confirmed.model.as_ref() != Some(value),
            C::Mode(value) => confirmed.mode.as_ref() != Some(value),
            C::Effort(value) => confirmed.effort.as_ref().map(|e| &e.effort) != Some(value),
        });
        let (Some(change), Some(callback)) =
            (state.prestart.first().cloned(), self.callback.clone())
        else {
            return;
        };
        state.prestart_sent = true;
        let receipt = callback(ChatIntent::ChangeSetting { change }, cx);
        self.control_receipt = Some(receipt.clone());
        if let ReceiptState::Rejected(reason) | ReceiptState::Uncertain(reason) = receipt.state {
            let state = &mut self.composer_state;
            state.prestart.remove(0);
            state.prestart_sent = false;
            state.notice = Some(reason);
            self.reproject();
        }
        Self::notify_transcript(cx);
    }
    pub(crate) fn choose_checkout(
        &mut self,
        path: &str,
        label: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_state.picker = None;
        // Iced's set_checkout rewrites the tab and workspace files; the preview
        // may not, so the choice is shown but not applied.
        if self.composer_state.checkout_locked.is_none()
            && self.composer_state.checkout_path.as_deref() != Some(path)
        {
            if self.delegation_actions_live {
                cx.emit(crate::events::ComposerEvent::ChooseCheckout(path.into()));
            } else {
                self.composer_state.checkout_notice =
                    Some(format!("{label} · {}", crate::composer::NOT_IN_PREVIEW));
            }
        }
        self.focus_composer(window, cx);
        Self::notify_transcript(cx);
    }
    /// Iced posts `open_checkout`; the host validates and opens this checkout.
    pub(crate) fn open_checkout_in_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer_state.picker = None;
        window.dispatch_action(
            Box::new(OpenCheckout {
                path: self.composer_state.checkout_path.as_ref().map(Into::into),
            }),
            cx,
        );
        self.focus_composer(window, cx);
        Self::notify_transcript(cx);
    }
    pub(crate) fn close_picker(&mut self, cx: &mut Context<Self>) {
        self.composer_state.picker = None;
        Self::notify_transcript(cx);
    }
    pub(crate) fn toggle_picker(
        &mut self,
        picker: crate::pickers::Picker,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if picker == crate::pickers::Picker::Checkout {
            // Opening the current checkout is safe even when this chat cannot send.
            // Keep checkout changes behind the existing read-only fence.
            if self.read_only_reason.is_none()
                && self.composer_state.checkout_locked.is_none()
                && let Some(source) = &self.checkout_source
            {
                self.composer_state.checkout_choices = source(cx);
            }
        } else if !self.settings_enabled() || self.composer_state.catalog.options(picker).is_empty()
        {
            return;
        }
        self.focus_composer(window, cx);
        self.review.open = false;
        self.composer_state.picker = if self.composer_state.picker == Some(picker) {
            None
        } else {
            Some(picker)
        };
        Self::notify_transcript(cx);
    }
    pub(crate) fn choose_setting(
        &mut self,
        change: gitterm_core::chat::types::SettingChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_state.picker = None;
        if self.settings_enabled() && self.composer_state.catalog.offers(&change) {
            let selected = self
                .composer_state
                .catalog
                .models
                .iter()
                .chain(&self.composer_state.catalog.efforts)
                .chain(&self.composer_state.catalog.modes)
                .any(|row| row.change == change && row.selected);
            if !selected && !self.composer_state.commands_ready {
                let state = &mut self.composer_state;
                state
                    .prestart
                    .retain(|held| std::mem::discriminant(held) != std::mem::discriminant(&change));
                state.prestart.push(change.clone());
                cx.emit(crate::events::ComposerEvent::SettingConfigured(change));
                self.reproject();
            } else if !selected && let Some(callback) = &self.callback {
                let receipt = callback(ChatIntent::ChangeSetting { change }, cx);
                self.control_receipt = Some(receipt.clone());
                if let ReceiptState::Rejected(reason) | ReceiptState::Uncertain(reason) =
                    receipt.state
                {
                    self.composer_state.notice = Some(reason);
                }
            }
        }
        self.focus_composer(window, cx);
        Self::notify_transcript(cx);
    }
    fn cycle_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(change) = self
            .composer_state
            .catalog
            .cycle_mode(self.composer_state.pending_setting.as_ref())
        {
            self.choose_setting(change, window, cx);
        }
    }
    fn send_blocked(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.read_only_reason.is_some()
            || self.submission_unavailable.is_some()
            || self.callback.is_none()
            // Iced's sendAllowed gates on requests, never the previous prompt's
            // transport receipt. Each Send is a new message; core owns queueing.
            || self.composer_state.pending_request
            || self.preparing_image.is_some()
            || self.composer.update(cx, |input, cx| {
                input.marked_text_range(window, cx).is_some()
            })
            || (self.composer.read(cx).value().trim().is_empty() && self.images.is_empty())
    }
    pub(crate) fn withdraw(&mut self, message_id: String, cx: &mut Context<Self>) {
        if self.read_only_reason.is_none()
            && let Some(callback) = &self.callback
        {
            self.control_receipt = Some(callback(ChatIntent::Withdraw { message_id }, cx));
            Self::notify_transcript(cx);
        }
    }
    pub(crate) fn reopen_slash(&mut self, cx: &mut Context<Self>) {
        self.composer_state.slash_dismissed = false;
        Self::notify_transcript(cx);
    }
    pub(crate) fn select_slash(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only_reason.is_some()
            || self.composer.update(cx, |input, cx| {
                input.marked_text_range(window, cx).is_some()
            })
        {
            return;
        }
        self.composer.update(cx, |input, cx| {
            let draft = format!("/{name} ");
            let end = draft.len();
            input.set_value(draft, window, cx);
            input.set_selected_range(end..end, cx);
            input.focus_handle(cx).focus(window, cx);
        });
        Self::notify_transcript(cx);
    }
    fn slash_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.read_only_reason.is_some()
            || !self.composer.read(cx).focus_handle(cx).is_focused(window)
            || self.composer.update(cx, |input, cx| {
                input.marked_text_range(window, cx).is_some()
            })
        {
            return false;
        }
        let draft = self.composer.read(cx).value();
        if self.composer.read(cx).selected_range().start != draft.len() {
            return false;
        }
        match self.composer_state.slash_key(&draft, key) {
            crate::composer::SlashOutcome::Ignored => return false,
            crate::composer::SlashOutcome::Handled => {}
            crate::composer::SlashOutcome::Fill { name, submit } => {
                self.select_slash(&name, window, cx);
                if submit {
                    self.send(window, cx);
                }
            }
        }
        self.slash_scroll
            .scroll_to_item(self.composer_state.slash_index + 1);
        window.prevent_default();
        cx.stop_propagation();
        Self::notify_transcript(cx);
        true
    }
    pub(crate) fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.send_blocked(window, cx) {
            return;
        }
        let text = self.composer.read(cx).value().to_string();
        if text.trim().is_empty() && self.images.is_empty() {
            return;
        }
        if let Some(callback) = &self.callback {
            self.submitted_draft = Some(gitterm_core::chat::types::UserPrompt {
                text: text.clone(),
                images: self.images.clone(),
                id: None,
            });
            let receipt = callback(
                ChatIntent::Send {
                    text,
                    images: self.images.clone(),
                },
                cx,
            );
            self.submission = Some(receipt.clone());
            // Iced empties the box and attachments as it posts the message; a
            // rejected or uncertain receipt puts the draft back (below).
            self.composer
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.images.clear();
            self.image_previews.clear();
            self.update_receipt(receipt, window, cx);
        }
        Self::notify_transcript(cx);
    }
    pub fn reject_unopened_draft(
        &mut self,
        reason: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.submission_unavailable.as_deref() == reason {
            return;
        }
        if self.composer_state.notice == self.submission_unavailable {
            self.composer_state.notice = None;
        }
        self.submission_unavailable = reason.map(str::to_owned);
        if let Some(reason) = reason {
            self.restore_unopened_draft(reason, window, cx);
        } else {
            Self::notify_transcript(cx);
        }
    }

    pub fn restore_unopened_draft(
        &mut self,
        reason: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_state.notice = Some(reason.into());
        if let Some(mut receipt) = self.submission.clone()
            && receipt.state == ReceiptState::ChannelAccepted
        {
            receipt.state = ReceiptState::Rejected(reason.into());
            self.update_receipt(receipt, window, cx);
        } else {
            Self::notify_transcript(cx);
        }
    }

    /// Apply only the matching attempt. Keep rejected/uncertain drafts intact;
    /// a write or terminal receipt clears only the exact draft, preserving newer edits.
    pub fn update_receipt(
        &mut self,
        receipt: Receipt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .submission
            .as_ref()
            .is_some_and(|old| old.accepts_update(&receipt))
            && matches!(
                receipt.state,
                ReceiptState::Written | ReceiptState::Resolved
            )
            && let Some(draft) = self.submitted_draft.take()
            && self.composer.read(cx).value().as_str() == draft.text
            && self.images == draft.images
        {
            self.composer
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.images.clear();
            self.image_previews.clear();
        }
        if self
            .submission
            .as_ref()
            .is_some_and(|old| old.accepts_update(&receipt))
            && matches!(
                receipt.state,
                ReceiptState::Rejected(_) | ReceiptState::Uncertain(_)
            )
            && let Some(draft) = self.submitted_draft.take()
        {
            // Newer edits win; only what the user has not retyped comes back.
            if self.composer.read(cx).value().is_empty() {
                self.composer
                    .update(cx, |input, cx| input.set_value(draft.text, window, cx));
            }
            if self.images.is_empty() {
                self.image_previews = vec![None; draft.images.len()];
                self.images = draft.images;
            }
        }
        self.sync_receipt(&receipt, cx);
    }
    fn sync_receipt(&mut self, receipt: &Receipt, cx: &mut Context<Self>) {
        if self
            .submission
            .as_ref()
            .is_some_and(|old| old.accepts_update(receipt))
        {
            self.submission = Some(receipt.clone());
        }
        if self
            .control_receipt
            .as_ref()
            .is_some_and(|old| old.accepts_update(receipt))
        {
            self.control_receipt = Some(receipt.clone());
        }
        for card in self.cards.values() {
            card.update(cx, |card, cx| card.update_receipt(receipt, cx));
        }
        Self::notify_transcript(cx);
    }
    /// Consume reducer presentation effects even when State::revision is unchanged.
    pub fn present(
        &mut self,
        source: &gitterm_core::chat::state::RuntimeStamp,
        state: &gitterm_core::chat::state::State,
        update: Update,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.present_all(source, state, vec![update], window, cx);
    }
    /// Apply queued updates in order. `state` is the state after the last one.
    /// A chat that worked while hidden can queue hundreds, so work that covers
    /// the whole conversation runs once for all of them.
    pub fn present_all(
        &mut self,
        source: &gitterm_core::chat::state::RuntimeStamp,
        state: &gitterm_core::chat::state::State,
        updates: Vec<Update>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if updates.is_empty() || !state.accepts_stream(source, &source.target) {
            return;
        }
        if self
            .projection_runtime
            .as_ref()
            .is_some_and(|previous| !state.accepts_stream(previous, &source.target))
        {
            self.cards.clear();
            self.composer_state.notice = None;
            self.row_views.fill(None);
            if let Some(receipt) = &mut self.submission
                && matches!(
                    receipt.state,
                    ReceiptState::ChannelAccepted | ReceiptState::Written
                )
            {
                receipt.state = ReceiptState::Uncertain(
                    "Runtime replaced before an authoritative outcome".into(),
                );
            }
        }
        self.projection_runtime = Some(source.clone());
        let mut following = None;
        let last = updates.len() - 1;
        for (index, update) in updates.into_iter().enumerate() {
            // Every update sees the same state, so projecting it again changes
            // nothing but two things: an effect can close the picker, and the
            // projection after the one that ends a pre-start pick drops it.
            if index == 0
                || index == last
                || update.event.as_ref().is_some_and(|effects| {
                    !effects.notices.is_empty() || effects.settings_changed.is_some()
                })
            {
                self.composer_state.project(state, update.event.as_ref());
                self.project_remote_checkout();
            }
            match &update.presentation {
                Some(Presentation::Replay) => self.composer_state.activity_replayed = true,
                Some(Presentation::Append(events))
                    if events.iter().any(|event| {
                        matches!(
                            event,
                            gitterm_core::chat::state::AgentEvent::Harness(
                                HarnessEvent::TurnStarted { .. }
                            )
                        )
                    }) =>
                {
                    self.composer_state.activity_replayed = false
                }
                _ => {}
            }
            // A request the state no longer holds resolves as soon as its row
            // exists: turn ends and receipts later in the queue read that.
            let mut requests = index == 0;
            match update.presentation {
                Some(Presentation::Replay) => {
                    self.present_replay(source, state, cx);
                    following = None;
                    requests = true;
                }
                Some(Presentation::Append(events)) => {
                    for event in events {
                        let was_following = self.scroller.read(cx).is_following_tail();
                        let count = self.model.rows.len();
                        let changed = self.model.apply_agent(&event);
                        requests |= changed
                            .iter()
                            .copied()
                            .chain(count..self.model.rows.len())
                            .chain(self.model.insertions.iter().flat_map(|insertion| {
                                insertion.index..insertion.index + insertion.count
                            }))
                            .any(|row| self.model.rows[row].request.is_some());
                        self.apply_rows(count, was_following, changed, cx);
                        following = Some(was_following);
                    }
                }
                None => {}
            }
            if requests {
                self.sync_requests(source, state, cx);
            }
            for receipt in update.receipts {
                self.update_receipt(receipt, window, cx);
            }
        }
        self.shadow = (!self.composer_state.commands_ready).then(|| {
            let mut shadow = gitterm_core::chat::state::State::default();
            shadow.conversation = state.conversation.clone();
            shadow.session_id = state.session_id.clone();
            shadow.acknowledged = state.acknowledged.clone();
            shadow.checkout = state.checkout.clone();
            shadow
        });
        self.schedule_prestart(cx);
        if let Some(following) = following {
            self.settle_rows(following, cx);
        } else {
            self.refresh_external_roster();
            self.sync_card_and_activity_clocks(cx);
        }
        // Create the first card even before the transcript has ever been measured.
        self.pending_panel(window, cx);
        self.turn_running = matches!(
            state.state,
            gitterm_core::chat::types::AgentSessionState::Streaming
        );
        self.sync_queued(cx);
        Self::notify_transcript(cx);
    }
    fn present_replay(
        &mut self,
        source: &gitterm_core::chat::state::RuntimeStamp,
        state: &gitterm_core::chat::state::State,
        cx: &mut Context<Self>,
    ) {
        self.derived = derived::Cache::default();
        self.model = ChatModel::from_timed_conversation(
            &state.conversation,
            &state.history_source_times,
            self.composer_state.backend,
        );
        for run in self.external_runs.values() {
            self.model.upsert_codex_exec(run);
        }
        for row in &mut self.model.rows {
            if let Some(request) = &mut row.request
                && !request.resolved
            {
                request.identity = state.request_identity(source, &request.owner, &request.id);
                request.resolved = request.identity.is_none();
            }
        }
        // Row IDs are positional after prepend; never reuse a card under a new request.
        let old_cards = std::mem::take(&mut self.cards);
        for row in &self.model.rows {
            if row.request.is_some()
                && let Some(card) = old_cards
                    .values()
                    .find(|card| card.read(cx).matches_request(row))
            {
                card.update(cx, |card, cx| {
                    card.sync(row.clone(), self.read_only_reason.is_some(), cx)
                });
                self.cards.insert(row.id, card.clone());
            }
        }
        self.row_views = vec![None; self.model.rows.len()];
        self.recent_rows.clear();
        self.folded.clear();
        self.retained_edit_expansion.clear();
        self.retained_finding_selection.clear();
        self.folded_turns.clear();
        self.open_runs.clear();
        self.open_work.clear();
        self.open_subs.clear();
        self.completed_seen = self.model.completed_turns.len();
        self.open_folds_for_attention();
        self.history_start = self.derived.get(&self.model).initial_start();
        self.scroller
            .update(cx, |scroller, cx| scroller.reset(self.model.rows.len(), cx));
        self.reset_find(cx);
    }
    fn sync_requests(
        &mut self,
        source: &gitterm_core::chat::state::RuntimeStamp,
        state: &gitterm_core::chat::state::State,
        cx: &mut Context<Self>,
    ) {
        let mut requests_changed = false;
        for row in &mut self.model.rows {
            if let Some(request) = &mut row.request
                && !request.resolved
            {
                request.identity = state.request_identity(source, &request.owner, &request.id);
                request.resolved = request.identity.is_none();
                requests_changed |= request.resolved;
            }
            if let Some(card) = self.cards.get(&row.id) {
                card.update(cx, |card, cx| {
                    card.sync(row.clone(), self.read_only_reason.is_some(), cx)
                });
            }
        }
        if requests_changed {
            self.derived.invalidate();
        }
    }
    pub(crate) fn stop(&mut self, cx: &mut Context<Self>) {
        if self.read_only_reason.is_none()
            && self.turn_running
            && let Some(callback) = &self.callback
        {
            self.control_receipt = Some(callback(ChatIntent::Stop, cx));
            Self::notify_transcript(cx);
        }
    }
    fn jump(&mut self, cx: &mut Context<Self>) {
        self.new_messages = false;
        self.trim_history(cx);
        self.scroller
            .update(cx, |state, cx| state.scroll_to_end(cx));
        Self::notify_transcript(cx);
    }
    /// Retained scroll state for embedding hosts (independent of dock layout).
    pub fn scroller(&self) -> &Entity<MessageScrollerState> {
        &self.scroller
    }
    fn row(
        &mut self,
        index: usize,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<RowView> {
        self.recent_rows.retain(|(value, _)| *value != index);
        self.recent_rows.push_back((index, self.frame));
        // Rich text/diff entities are bounded even after walking through long
        // history, but never below what this frame draws: closed folds lay
        // out each hidden row, and a view dropped mid-frame is rebuilt on the
        // next, its long text unparsed and without height (the reader's place
        // then jumps), every frame.
        while self.recent_rows.len() > 96
            && self
                .recent_rows
                .front()
                .is_some_and(|(_, frame)| *frame != self.frame)
        {
            if let Some((old, _)) = self.recent_rows.pop_front()
                && let Some(view) = self.row_views[old].take()
            {
                let row = view.read(cx);
                self.folded.insert(row.row.id, row.open);
                if row.sub_open {
                    self.open_subs.insert(row.row.id);
                } else {
                    self.open_subs.remove(&row.row.id);
                }
                self.retained_edit_expansion
                    .insert(row.row.id, row.expanded_edits.clone());
                if let Some(selected) = &row.selected_findings {
                    self.retained_finding_selection
                        .insert(row.row.id, selected.clone());
                }
            }
        }
        if let Some(view) = &self.row_views[index] {
            return view.clone();
        }
        let row = self.model.rows[index].clone();
        let derived = self.derived.get(&self.model);
        let run = derived.run_at(index).cloned();
        let run_open = run.as_ref().is_none_or(|run| {
            self.open_runs
                .contains(&self.model.rows[run.range.start].id)
        });
        let hidden_by_run = run
            .as_ref()
            .is_some_and(|run| run.range.start != index && !run_open);
        let run_tooltip = run
            .as_ref()
            .map(|run| tool_runs::tooltip(&self.model.rows[run.range.clone()]))
            .unwrap_or_default();
        let run_live = run.as_ref().is_some_and(|run| {
            self.model
                .live_turn_start()
                .is_some_and(|live| run.range.start >= live)
        });
        let run_summary = run
            .filter(|run| run.range.start == index)
            .map(|run| run.label);
        let turn = derived.turn_at(index).cloned();
        let turn_collapsed = turn.as_ref().is_some_and(|turn| {
            self.folded_turns
                .contains(&self.model.rows[turn.user_row].id)
        });
        let work = derived.work_at(index).cloned();
        let work_open = work.as_ref().is_none_or(|fold| {
            self.open_work
                .contains(&self.model.rows[fold.range.start].id)
        });
        let hidden_by_work = work
            .as_ref()
            .is_some_and(|fold| fold.range.start != index && !work_open);
        let in_work = work.is_some();
        let work_first = work.as_ref().is_some_and(|fold| fold.range.start == index);
        let work_last = work
            .as_ref()
            .is_some_and(|fold| fold.range.end == index + 1);
        let work_failed = work.as_ref().map_or(0, |fold| fold.failed);
        let work_summary = work
            .filter(|fold| fold.range.start == index)
            .map(|fold| fold.label);
        let work_owner = cx.entity().downgrade();
        let work_toggle: TurnToggle = Rc::new(move |id, cx| {
            _ = work_owner.update(cx, |view, cx| {
                let opening = view.open_work.insert(id);
                if !opening {
                    view.open_work.remove(&id);
                }
                view.scroller
                    .update(cx, |state, cx| state.hold_for_toggle(opening, true, cx));
                view.sync_runs(cx);
            });
        });
        let run_owner = cx.entity().downgrade();
        let run_toggle: TurnToggle = Rc::new(move |id, cx| {
            _ = run_owner.update(cx, |view, cx| {
                let opening = view.open_runs.insert(id);
                if !opening {
                    view.open_runs.remove(&id);
                }
                view.scroller
                    .update(cx, |state, cx| state.hold_for_toggle(opening, true, cx));
                view.sync_runs(cx);
            });
        });
        let owner = cx.entity().downgrade();
        let action: RowAction = Rc::new(move |action, cx| {
            _ = owner.update(cx, |view, cx| view.transcript_action(action, cx));
        });
        let visual_owner = cx.entity().downgrade();
        let visual_expand: visual::VisualExpand = Rc::new(move |reply, cx| {
            _ = visual_owner.update(cx, |view, cx| {
                view.expanded_visual = reply;
                Self::notify_transcript(cx);
            });
        });
        let scroller = self.scroller.clone();
        let open = self.folded.get(&row.id).copied();
        let queued = self.queued_tag(&row);
        let block_gap = self.block_top_gap(index);
        let markdown = self.derived.markdown_body(&row);
        let view = cx.new(|cx| {
            let mut view = RowView::with_markdown(
                row,
                &markdown,
                index,
                scroller,
                self.worker_open.clone(),
                cx,
            );
            if let Some(open) = open
                && view.worker_key().is_none()
            {
                view.open = open;
            }
            view.sub_open = self.open_subs.contains(&view.row.id);
            view.cwd = self.composer_state.checkout_path.clone();
            view.expanded_edits = self
                .retained_edit_expansion
                .get(&view.row.id)
                .cloned()
                .unwrap_or_default();
            view.selected_findings = self.retained_finding_selection.get(&view.row.id).cloned();
            view.action = action;
            view.flashed = self.flashed_row == Some(view.row.id);
            view.busy = self.composer_state.streaming;
            view.appearance = self.appearance;
            view.column_width = self.column_width().map(|width| width - 28.);
            view.work_toggle = work_toggle;
            view.work_summary = work_summary;
            view.work_failed = work_failed;
            view.work_open = work_open;
            view.in_work = in_work;
            view.work_first = work_first;
            view.work_last = work_last;
            view.hidden_by_work = hidden_by_work;
            view.run_toggle = run_toggle;
            view.run_summary = run_summary;
            view.run_live = run_live;
            view.run_tooltip = run_tooltip;
            view.run_open = run_open;
            view.hidden_by_run = hidden_by_run;
            view.hidden_by_turn =
                turn_collapsed && turn.as_ref().is_some_and(|turn| turn.contains(index));
            view.visual_expand = visual_expand;
            view.visual_placements = self.visual_placements.clone();
            view.queued = queued;
            view.top_gap = block_gap;
            view.sync_visual(cx);
            view
        });
        self.row_views[index] = Some(view.clone());
        self.update_row_find(index, cx);
        view
    }
    fn sync_runs(&mut self, cx: &mut Context<Self>) {
        let derived = self.derived.get(&self.model);
        for (index, view) in self.row_views.iter().enumerate() {
            let Some(view) = view else { continue };
            let run = derived.run_at(index);
            let tooltip = run
                .map(|run| tool_runs::tooltip(&self.model.rows[run.range.clone()]))
                .unwrap_or_default();
            let summary = run
                .filter(|run| run.range.start == index)
                .map(|run| run.label.clone());
            let run_live = run.is_some_and(|run| {
                self.model
                    .live_turn_start()
                    .is_some_and(|live| run.range.start >= live)
            });
            let open = run.is_none_or(|run| {
                self.open_runs
                    .contains(&self.model.rows[run.range.start].id)
            });
            let hidden = run.is_some_and(|run| run.range.start != index && !open);
            let work = derived.work_at(index);
            let work_summary = work
                .filter(|fold| fold.range.start == index)
                .map(|fold| fold.label.clone());
            let work_failed = work.map_or(0, |fold| fold.failed);
            let work_open = work.is_none_or(|fold| {
                self.open_work
                    .contains(&self.model.rows[fold.range.start].id)
            });
            let hidden_by_work = work.is_some_and(|fold| fold.range.start != index && !work_open);
            let in_work = work.is_some();
            let work_first = work.is_some_and(|fold| fold.range.start == index);
            let work_last = work.is_some_and(|fold| fold.range.end == index + 1);
            view.update(cx, |view, cx| {
                if view.work_summary != work_summary
                    || view.work_failed != work_failed
                    || view.work_open != work_open
                    || view.in_work != in_work
                    || view.work_first != work_first
                    || view.work_last != work_last
                    || view.hidden_by_work != hidden_by_work
                    || view.run_summary != summary
                    || view.run_live != run_live
                    || view.run_tooltip != tooltip
                    || view.run_open != open
                    || view.hidden_by_run != hidden
                {
                    view.work_summary = work_summary;
                    view.work_failed = work_failed;
                    view.work_open = work_open;
                    view.in_work = in_work;
                    view.work_first = work_first;
                    view.work_last = work_last;
                    view.hidden_by_work = hidden_by_work;
                    view.run_summary = summary;
                    view.run_live = run_live;
                    view.run_tooltip = tooltip;
                    view.run_open = open;
                    view.hidden_by_run = hidden;
                    view.scroller
                        .update(cx, |state, cx| state.remeasure_items(index..index + 1, cx));
                    cx.notify();
                }
            });
        }
    }
    fn pending_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let derived = self.derived.get(&self.model);
        let pending = &derived.pending;
        if pending.is_empty() {
            return div().into_any_element();
        }
        // Worker delivery is gated; it must not strand a parent's answerable request.
        let position = pending
            .iter()
            .position(|&index| {
                self.model.rows[index]
                    .request
                    .as_ref()
                    .unwrap()
                    .owner
                    .is_empty()
            })
            .unwrap_or(0);
        let index = pending[position];
        let row = self.model.rows[index].clone();
        let card = self
            .cards
            .entry(row.id)
            .or_insert_with(|| {
                cx.new(|cx| {
                    let mut card = CardView::new(
                        row,
                        self.callback.clone(),
                        self.read_only_reason.is_some(),
                        window,
                        cx,
                    );
                    card.preview = self.preview;
                    card
                })
            })
            .clone();
        card.update(cx, |card, cx| {
            if card.appearance != self.appearance || card.pending_count != pending.len() {
                card.appearance = self.appearance;
                card.pending_count = pending.len();
                cx.notify();
            }
        });
        div()
            .id("pending-request-panel")
            .debug_selector(|| "pending-request-panel".into())
            .max_h(window.viewport_size().height * 0.45)
            .overflow_y_scroll()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(6.))
            .px(px(12.))
            .py(px(10.))
            .border_1()
            .border_color(rgb(self.appearance.palette().warn))
            .bg(rgb(self.appearance.palette().block))
            .rounded(px(8.))
            .when(position > 0, |panel| {
                panel.child("Earlier worker requests · read-only")
            })
            .child(
                div()
                    .debug_selector(|| "pending-request-card".into())
                    .child(card),
            )
            .into_any_element()
    }
    #[cfg(test)]
    fn toggle_turn(&mut self, id: u64, cx: &mut Context<Self>) {
        if !self.folded_turns.insert(id) {
            self.folded_turns.remove(&id);
        }
        self.sync_turn_visibility(cx);
    }
    fn sync_turn_visibility(&mut self, cx: &mut Context<Self>) {
        let derived = self.derived.get(&self.model);
        let hidden = (0..self.model.rows.len())
            .map(|index| {
                derived
                    .turn_at(index)
                    .filter(|turn| turn.contains(index))
                    .is_some_and(|turn| {
                        self.folded_turns
                            .contains(&self.model.rows[turn.user_row].id)
                    })
            })
            .collect::<Vec<_>>();
        for (index, view) in self.row_views.iter().enumerate() {
            if let Some(view) = view {
                view.update(cx, |row, cx| {
                    if row.hidden_by_turn != hidden[index] {
                        row.hidden_by_turn = hidden[index];
                        cx.notify();
                    }
                });
            }
        }
        self.scroller
            .update(cx, |state, cx| state.remeasure_items(0..hidden.len(), cx));
        Self::notify_transcript(cx);
    }
    fn start_replay(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.replay.take();
        self.model = ChatModel::default();
        self.derived = derived::Cache::default();
        self.row_views.clear();
        self.cards.clear();
        self.recent_rows.clear();
        self.folded.clear();
        self.open_runs.clear();
        self.open_work.clear();
        self.open_subs.clear();
        self.completed_seen = 0;
        self.turn_running = false;
        self.fixture_composer = gitterm_core::chat::state::State::default();
        self.composer_state = crate::composer::ComposerState::default();
        self.new_messages = false;
        self.replay_position = 0;
        self.scroller.update(cx, |state, cx| state.reset(0, cx));
        self.reset_find(cx);
        let records = self.records.clone();
        self.replay = Some(cx.spawn(async move |this, cx| {
            for record in records.iter() {
                cx.background_executor()
                    .timer(Duration::from_millis(35))
                    .await;
                if this
                    .update(cx, |this, cx| this.append_record(record, cx))
                    .is_err()
                {
                    return;
                }
            }
            _ = this.update(cx, |this, cx| {
                this.replay = None;
                Self::notify_transcript(cx);
            });
        }));
        Self::notify_transcript(cx);
    }
    /// Append one normalized live event. Only ingestion changes the transcript.
    pub fn append_event(&mut self, event: HarnessEvent, cx: &mut Context<Self>) {
        self.append_record(
            &Record {
                at_ms: None,
                entry: Entry::Harness(event),
            },
            cx,
        );
    }
    /// Append a timestamped transcript/fixture entry using the same live path.
    pub fn append_record(&mut self, record: &Record, cx: &mut Context<Self>) {
        if let Entry::ImportedOffer(offer) = &record.entry {
            self.imported_offer = offer.clone();
        }
        self.turn_running = running_after(&record.entry, self.turn_running);
        if let Entry::Harness(event) = &record.entry {
            if matches!(event, HarnessEvent::TurnStarted { .. }) {
                self.composer_state.activity_replayed = false;
            }
            let event = gitterm_core::chat::state::AgentEvent::Harness(event.clone());
            let effects = self
                .fixture_composer
                .reduce(gitterm_core::chat::state::Intent::Event(event.clone()));
            self.fixture_composer
                .reduce(gitterm_core::chat::state::Intent::Record {
                    event: event.clone(),
                    now_ms: None,
                });
            if matches!(
                event,
                gitterm_core::chat::state::AgentEvent::Harness(HarnessEvent::Ready { .. })
            ) {
                if let gitterm_core::chat::state::AgentEvent::Harness(HarnessEvent::Ready {
                    permission_mode: Some(mode),
                    ..
                }) = &event
                {
                    self.fixture_composer.acknowledged.mode = Some(mode.clone());
                }
                self.fixture_composer.conversation = vec![event];
            }
            self.composer_state.project(
                &self.fixture_composer,
                match &effects {
                    gitterm_core::chat::state::Effect::Event(effects) => Some(effects),
                    _ => None,
                },
            );
            self.schedule_prestart(cx);
        }
        let following = self.scroller.read(cx).is_following_tail();
        let count = self.model.rows.len();
        let changed = self.model.apply(record);
        self.sync_card_and_activity_clocks(cx);
        self.refresh_rows(count, following, changed, cx);
    }
    fn queued_tag(&self, row: &Row) -> Option<crate::composer::QueuedTag> {
        let id = row.prompt_id.as_deref()?;
        self.composer_state.queued_tag(
            id,
            self.read_only_reason.is_some() || self.callback.is_none(),
        )
    }
    /// The queue lives in core state; each live bubble follows its message.
    pub(crate) fn sync_queued(&mut self, cx: &mut Context<Self>) {
        for (index, view) in self.row_views.iter().enumerate() {
            let Some(view) = view else { continue };
            let tag = self.queued_tag(&self.model.rows[index]);
            if view.read(cx).queued != tag {
                view.update(cx, |view, cx| {
                    view.queued = tag;
                    cx.notify();
                });
                self.scroller.update(cx, |state, cx| {
                    state.remeasure_items(index..index + 1, cx);
                });
            }
        }
    }
    fn refresh_rows(
        &mut self,
        count: usize,
        following: bool,
        changed: Vec<usize>,
        cx: &mut Context<Self>,
    ) {
        self.apply_rows(count, following, changed, cx);
        self.settle_rows(following, cx);
    }
    /// What one model change needs, in proportion to the rows it touched.
    /// The caller runs `settle_rows` after the last one.
    fn apply_rows(
        &mut self,
        count: usize,
        following: bool,
        changed: Vec<usize>,
        cx: &mut Context<Self>,
    ) {
        let insertions = std::mem::take(&mut self.model.insertions);
        let split_rows = std::mem::take(&mut self.model.split_rows);
        let inserted: usize = insertions.iter().map(|insertion| insertion.count).sum();
        if !insertions.is_empty() {
            let mut old = std::mem::take(&mut self.row_views).into_iter();
            let mut shifts = Vec::with_capacity(insertions.len());
            let mut total = 0;
            for insertion in &insertions {
                let before = insertion.index - self.row_views.len();
                self.row_views.extend(old.by_ref().take(before));
                self.row_views
                    .extend(std::iter::repeat_n(None, insertion.count));
                shifts.push((insertion.index - total, total + insertion.count));
                total += insertion.count;
            }
            self.row_views.extend(old);
            let remap = |index: usize| {
                let at = shifts.partition_point(|(before, _)| *before <= index);
                index + at.checked_sub(1).map_or(0, |at| shifts[at].1)
            };
            for (index, _) in &mut self.recent_rows {
                *index = remap(*index);
            }
            self.history_start = remap(self.history_start);
            for found in &mut self.find.matches {
                found.row = remap(found.row);
            }
        }
        for insertion in &insertions {
            let index = insertion.index;
            let count = insertion.count;
            self.scroller
                .update(cx, |state, cx| state.insert(index, count, cx));
            if let Some(saved) = &self.find.saved_scroller {
                saved.update(cx, |state, cx| state.insert(index, count, cx));
            }
        }
        if let Some(first) = insertions.first() {
            for (index, view) in self.row_views.iter().enumerate().skip(first.index) {
                if let Some(view) = view {
                    view.update(cx, |view, _| view.index = index);
                }
            }
        }
        self.derived.invalidate();
        self.row_views.resize(self.model.rows.len(), None);
        // Iced opens a live thinking block (a replayed one starts closed)...
        let appended_start = count + inserted;
        let new_rows: Vec<_> = insertions
            .iter()
            .flat_map(|insertion| insertion.index..insertion.index + insertion.count)
            .chain(appended_start..self.model.rows.len())
            .collect();
        for &index in &new_rows {
            let row = &self.model.rows[index];
            if row.kind == RowKind::Thinking {
                self.folded.insert(row.id, true);
            }
        }
        for &(id, source) in &split_rows {
            if let Some(&open) = self.folded.get(&source) {
                self.folded.insert(id, open);
            } else {
                self.folded.remove(&id);
            }
        }
        // ...and closes a tool card when its result arrives, even one opened by hand.
        for id in std::mem::take(&mut self.model.completions) {
            self.folded.insert(id, false);
            if let Some(view) = self
                .model
                .rows
                .iter()
                .position(|row| row.id == id)
                .and_then(|index| self.row_views[index].as_ref())
            {
                view.update(cx, |view, _| view.open = false);
            }
        }
        // Iced removes a finished turn's live runs; its folds start fresh.
        for turn in &self.model.completed_turns[self.completed_seen..] {
            for row in &self.model.rows[turn.rows.clone()] {
                self.open_runs.remove(&row.id);
            }
        }
        self.completed_seen = self.model.completed_turns.len();
        // Iced's `openFoldsAround` for a subagent that resumed or asks.
        for id in std::mem::take(&mut self.model.reopened) {
            if let Some(index) = self.model.rows.iter().position(|row| row.id == id) {
                self.open_folds_around(index);
            }
        }
        if !changed.is_empty() && !following && insertions.is_empty() {
            self.new_messages = true;
        }
        let prompt = new_rows
            .iter()
            .any(|&index| self.model.rows[index].kind == RowKind::User);
        let output = self.model.rows.len() > count || !changed.is_empty();
        self.scroller.update(cx, |state, cx| {
            state.append(self.model.rows.len() - count - inserted, cx);
            for &index in &changed {
                state.remeasure_items(index..index + 1, cx);
            }
            if output {
                state.follow_output(cx);
            }
            if prompt {
                state.follow_prompt(cx);
            }
        });
        for &index in &changed {
            if let Some(card) = self.cards.get(&self.model.rows[index].id) {
                card.update(cx, |card, cx| {
                    card.sync(
                        self.model.rows[index].clone(),
                        self.read_only_reason.is_some(),
                        cx,
                    )
                });
            }
            if let Some(view) = &self.row_views[index] {
                let row = self.model.rows[index].clone();
                view.update(cx, |view, cx| view.set_row(row, cx));
            }
        }
        if self.find_open && !self.find.query.is_empty() {
            self.find.refresh(&self.model, &changed, &split_rows);
            for index in 0..self.row_views.len() {
                self.update_row_find(index, cx);
            }
        }
        self.replay_position += 1;
    }
    /// Whole-conversation work, once after a run of `apply_rows`.
    /// `following` is whether the last change found the transcript at its end.
    fn settle_rows(&mut self, following: bool, cx: &mut Context<Self>) {
        self.refresh_external_roster();
        self.sync_card_and_activity_clocks(cx);
        if following && !self.find_open {
            self.trim_history(cx);
        }
        self.restore_history_after_fold(cx);
        self.sync_block_gaps(cx);
        self.sync_runs(cx);
        self.sync_queued(cx);
        Self::notify_transcript(cx);
    }
}
impl Focusable for ChatView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frame += 1;
        let palette = self.appearance.palette();
        let roster_now_ms = crate::composer::now_ms();
        let roster_counts =
            roster::visible_counts(&self.roster, &self.roster_hidden, roster_now_ms);
        // `set_read_only` has no window; the placeholder follows it here.
        let placeholder = self
            .composer_state
            .placeholder(self.read_only_reason.is_some());
        if self.composer.read(cx).presentation().placeholder().as_ref() != placeholder.as_str() {
            self.composer.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx)
            });
        }
        let send_blocked = self.send_blocked(window, cx);
        let composer_focused = self.composer.read(cx).focus_handle(cx).is_focused(window);
        let mut context = String::from("NativeChat");
        if self.review.open {
            context.push_str(" IcedReview");
        }
        if composer_focused && self.read_only_reason.is_none() {
            context.push_str(" IcedComposer");
            let draft = self.composer.read(cx).value();
            if self.composer.read(cx).selected_range().start == draft.len()
                && !self.composer_state.slash_matches(&draft).is_empty()
            {
                context.push_str(" IcedSlash");
            }
        }
        let column = div()
            .id("native-chat")
            .debug_selector(|| "native-chat".into())
            .key_context(context.as_str())
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape"
                    && let Some(visual) = this.expanded_visual.clone()
                {
                    visual.update(cx, |visual, cx| visual.collapse(cx));
                    window.prevent_default();
                    cx.stop_propagation();
                    return;
                }
                if this.review.open && event.keystroke.key == "escape" {
                    this.close_review(window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(|this, _: &SubmitReview, _, cx| this.submit_review(cx)))
            .on_action(cx.listener(|this, _: &CycleMode, window, cx| this.cycle_mode(window, cx)))
            .on_action(cx.listener(|this, _: &SubmitPrompt, window, cx| this.send(window, cx)))
            .on_action(cx.listener(|this, _: &Newline, window, cx| {
                if this.read_only_reason.is_none()
                    && this.composer.read(cx).focus_handle(cx).is_focused(window)
                {
                    window.dispatch_action(
                        Box::new(InputEnter {
                            shift: true,
                            secondary: false,
                        }),
                        cx,
                    );
                }
            }))
            .on_action(cx.listener(|this, _: &SlashNext, w, cx| {
                this.slash_key("down", w, cx);
            }))
            .on_action(cx.listener(|this, _: &SlashPrevious, w, cx| {
                this.slash_key("up", w, cx);
            }))
            .on_action(cx.listener(|this, _: &FillSlash, w, cx| {
                this.slash_key("tab", w, cx);
            }))
            .on_action(cx.listener(|this, _: &SubmitSlash, w, cx| {
                this.slash_key("enter", w, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseSlash, w, cx| {
                this.slash_key("escape", w, cx);
            }))
            .capture_action(cx.listener(|this, action: &InputEnter, window, cx| {
                // The native Input binding owns Cmd+Enter before the ancestor
                // host keymap. Route its secondary Enter through the same outcome.
                if this.review.open && action.secondary {
                    this.submit_review(cx);
                    window.prevent_default();
                    cx.stop_propagation();
                } else if action.shift || action.secondary || !this.slash_key("enter", window, cx) {
                    cx.propagate();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, window, cx| {
                if !this.slash_key("down", window, cx) {
                    cx.propagate();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                if !this.slash_key("up", window, cx) {
                    cx.propagate();
                }
            }))
            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                if !this.slash_key("tab", window, cx) {
                    cx.propagate();
                }
            }))
            .capture_action(cx.listener(|this, _: &InputEscape, window, cx| {
                if this.review.open {
                    this.close_review(window, cx);
                } else if this.composer_state.picker.take().is_some() {
                    Self::notify_transcript(cx);
                } else if !this.slash_key("escape", window, cx) {
                    cx.propagate();
                }
            }))
            .on_click(cx.listener(|this, _, window, cx| {
                if this.review.open {
                    this.close_review(window, cx);
                }
                this.composer_state.picker = None;
                this.composer_state.slash_dismissed = true;
                Self::notify_transcript(cx);
            }))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    // A child input/selection may already have claimed focus during bubbling.
                    if !this.focus.contains_focused(window, cx) {
                        this.focus.focus(window, cx);
                    }
                }),
            )
            // Textarea propagates submit Enter; consume it so platform text input
            // cannot insert a newline into an empty draft after the submit event.
            .on_action(cx.listener(|this, _: &InputEnter, window, cx| {
                if !this.composer.read(cx).focus_handle(cx).is_focused(window) {
                    cx.propagate();
                }
            }))
            .capture_action(cx.listener(|this, _: &InputCopy, window, cx| {
                if this.copy_focused_text(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(|this, _: &ScrollLineUp, w, cx| {
                this.scroll_key(scroll::ScrollKey::LineUp, w, cx)
            }))
            .on_action(cx.listener(|this, _: &ScrollLineDown, w, cx| {
                this.scroll_key(scroll::ScrollKey::LineDown, w, cx)
            }))
            .on_action(cx.listener(|this, _: &ScrollPageUp, w, cx| {
                this.scroll_key(scroll::ScrollKey::PageUp, w, cx)
            }))
            .on_action(cx.listener(|this, _: &ScrollPageDown, w, cx| {
                this.scroll_key(scroll::ScrollKey::PageDown, w, cx)
            }))
            .on_action(cx.listener(|this, _: &ScrollTop, w, cx| {
                this.scroll_key(scroll::ScrollKey::Top, w, cx)
            }))
            .on_action(cx.listener(|this, _: &ScrollEnd, w, cx| {
                this.scroll_key(scroll::ScrollKey::End, w, cx)
            }))
            .on_action(cx.listener(Self::open_find))
            .on_action(cx.listener(|this, action: &CloseFind, window, cx| {
                if this.review.open {
                    this.close_review(window, cx);
                } else if this.find_open {
                    this.close_find(action, window, cx);
                } else if this.composer_state.picker.take().is_some() {
                    Self::notify_transcript(cx);
                } else if this.model.pending_rows().is_empty() {
                    // Iced forwards Escape to the host unless a page layer
                    // (find, a menu, the review popover, the request panel)
                    // is open.
                    cx.propagate();
                }
            }))
            .on_action(
                cx.listener(|this, _: &NextMatch, window, cx| this.navigate(false, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &PreviousMatch, window, cx| this.navigate(true, window, cx)),
            )
            .on_action(cx.listener(|this, _: &CopyPlain, window, cx| this.copy(false, window, cx)))
            .on_action(
                cx.listener(|this, _: &CopyMarkdown, window, cx| this.copy(true, window, cx)),
            )
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(10.))
            .bg(rgb(palette.base))
            .text_color(rgb(palette.fg))
            .font_family(".SystemUIFont")
            .text_size(px(self.appearance.font_size))
            .when(self.find_open, |view| view.child(self.find_bar(cx)))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .relative()
                    .child(if self.timed_cards.is_empty() {
                        self.transcript_surface
                            .clone()
                            .cached(StyleRefinement::default().size_full())
                            .into_any_element()
                    } else {
                        // Running card headers contain a second elapsed display.
                        // Preserve its paints until it has its own row boundary.
                        self.transcript_surface.clone().into_any_element()
                    })
                    .child(self.visual_placements.replay())
                    .children((self.roster_open && roster_counts.total() > 0).then(|| {
                        div()
                            .absolute()
                            // Six pixels above the footer across the eight-pixel gap.
                            .bottom(px(-2.))
                            .left_0()
                            .right_0()
                            .mx_auto()
                            .when_some(self.column_width(), |overlay, width| {
                                overlay.max_w(px(width))
                            })
                            // A short pane or a grown composer still leaves room above the roster.
                            .h(gpui::relative(0.55))
                            .max_h(window.viewport_size().height * 0.45)
                            .flex()
                            .flex_col()
                            .justify_end()
                            .child(roster::render(
                                &self.roster,
                                &self.roster_hidden,
                                self.roster_archive_count,
                                roster_now_ms,
                                self.appearance,
                                &self.roster_scroll,
                                &mut self.roster_clocks,
                                cx,
                            ))
                    })),
            )
            .child(
                div()
                    .when_some(self.column_width(), |footer, width| footer.max_w(px(width)))
                    .id("chat-footer")
                    .debug_selector(|| "chat-footer".into())
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .w_full()
                    .mx_auto()
                    .px(px(8.))
                    .pt(px(6.))
                    .pb(px(8.))
                    .relative()
                    .bg(rgb(palette.footer))
                    .border_1()
                    .border_color(rgb(palette.border))
                    .rounded(px(10.))
                    .child(self.render_imported_offer(cx))
                    // Iced shows no activity until a turn runs, and a
                    // read-only chat never runs one: no `Ready` there.
                    .children(
                        (self.composer_state.activity_visible() || roster_counts.total() > 0).then(
                            || {
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_end()
                                    .gap(px(8.))
                                    .w_full()
                                    .children(self.composer_state.activity_visible().then(|| {
                                        self.composer_state.render_activity(self.appearance)
                                    }))
                                    .children(roster::render_summary(
                                        roster_counts,
                                        self.roster_open,
                                        self.appearance,
                                        cx,
                                    ))
                            },
                        ),
                    )
                    .child(self.pending_panel(window, cx))
                    // Iced's `#read-only-note`, above the composer.
                    .children(self.read_only_reason.clone().map(|reason| {
                        div()
                            .id("chat-read-only-note")
                            .debug_selector(|| "chat-read-only-note".into())
                            .text_size(px(self.appearance.size(12.)))
                            .text_color(rgb(palette.muted))
                            .child(reason)
                    }))
                    .children(
                        // A prompt's ambiguous delivery is marked on its bubble
                        // (Iced's `.delivery-uncertain`), so only its refusal
                        // reaches the footer; a control command has no bubble.
                        self.submission
                            .iter()
                            .filter(|receipt| matches!(receipt.state, ReceiptState::Rejected(_)))
                            .chain(self.control_receipt.iter().filter(|receipt| {
                                matches!(
                                    receipt.state,
                                    ReceiptState::Rejected(_) | ReceiptState::Uncertain(_)
                                )
                            }))
                            .enumerate()
                            .map(|(index, receipt)| {
                                div()
                                    .id(("chat-command-error", index))
                                    .debug_selector(|| "chat-command-error".into())
                                    .text_size(px(self.appearance.size(12.)))
                                    .text_color(rgb(palette.err))
                                    .child(receipt.state.label())
                            }),
                    )
                    .children(
                        (!self.images.is_empty() || self.preparing_image.is_some())
                            .then(|| self.render_attachments(cx)),
                    )
                    .child(self.composer_state.render(
                        &self.composer,
                        &self.review,
                        self.read_only_reason.clone().or_else(|| {
                            self.callback
                                .is_none()
                                .then(|| "No session adapter attached".into())
                        }),
                        send_blocked,
                        &self.slash_scroll,
                        self.appearance,
                        window,
                        cx,
                    ))
                    .children(self.fresh_start_footer(cx)),
            );
        div()
            .size_full()
            .flex()
            .justify_center()
            .bg(rgb(palette.base))
            .relative()
            .child(column)
            .children(self.expanded_visual.clone().map(|visual| {
                div()
                    .absolute()
                    .top(px(8.))
                    .left(px(8.))
                    .right(px(8.))
                    .bottom(px(8.))
                    .flex()
                    .flex_col()
                    .child(visual)
            }))
    }
}

struct RowView {
    action: RowAction,
    flashed: bool,
    busy: bool,
    expanded_edits: HashSet<usize>,
    /// Iced's `card.selected`: unset until first rendered, then every finding id.
    selected_findings: Option<HashSet<String>>,
    run_tooltip: String,
    work_summary: Option<String>,
    work_open: bool,
    /// Inside a finished turn's fold: opened, Iced indents it as `.tf-body`.
    in_work: bool,
    work_first: bool,
    work_last: bool,
    hidden_by_work: bool,
    work_toggle: TurnToggle,
    column_width: Option<f32>,
    run_summary: Option<String>,
    run_live: bool,
    run_open: bool,
    hidden_by_run: bool,
    run_toggle: TurnToggle,
    appearance: ChatAppearance,
    sent_images: Vec<Result<attachments::Thumbnail, String>>,
    preparing_sent_images: Option<Task<()>>,
    row: Row,
    text: Entity<TextViewState>,
    // The component keys its highlighter by Arc identity. Keep immutable theme
    // configuration with the row so redraws do not interrupt a selection drag.
    markdown_highlight_theme: Arc<gpui_component::highlighter::HighlightTheme>,
    output_text: Option<Entity<TextViewState>>,
    open: bool,
    worker_open: Rc<RefCell<HashMap<String, bool>>>,
    /// Iced's nested `details.subagent`, closed until the human opens it.
    sub_open: bool,
    sub_text: Option<Entity<TextViewState>>,
    /// Iced's red `N failed` on this row's work fold summary.
    work_failed: usize,
    query: String,
    active: Option<usize>,
    reveal_pending: bool,
    highlight_signature: Option<u64>,
    copied: HashMap<CopyTarget, Task<()>>,
    index: usize,
    scroller: Entity<MessageScrollerState>,
    _subscription: Subscription,
    hidden_by_turn: bool,
    /// Iced's top margin left over once it collapses into the bottom
    /// margin of the block above (`block_top_gap`).
    top_gap: f32,
    visual: Option<Entity<visual::VisualReply>>,
    visual_expand: visual::VisualExpand,
    visual_placements: visual::VisualPlacements,
    visual_subscription: Option<Subscription>,
    /// Iced's queued tag on this prompt's bubble (C04).
    queued: Option<crate::composer::QueuedTag>,
    /// Iced's `chatCwd()`: an edit card shows its path relative to it.
    cwd: Option<String>,
    /// The result `<pre>` shows the whole output (find with tools on).
    output_full: bool,
}
impl RowView {
    fn with_markdown(
        row: Row,
        source: &str,
        index: usize,
        scroller: Entity<MessageScrollerState>,
        worker_open: Rc<RefCell<HashMap<String, bool>>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let text = cx.new(|cx| {
            TextViewState::markdown(source, cx)
                .selectable(true)
                .scrollable(row.tool.is_some())
                .motion(TextViewMotion::default().with_stream_fade(Duration::from_millis(280)))
        });
        let subscription = cx.observe(&text, |this, _, cx| {
            this.scroller.update(cx, |state, cx| {
                state.remeasure_items(this.index..this.index + 1, cx);
            });
            cx.notify();
        });
        let open = match (&row.delegation, &row.tool) {
            (None, None) if row.external_run.is_some() => false,
            (Some(card), _) => !card.is_worker() && card.delegation.dismissed_at.is_none(),
            // Iced opens a tool card, live or replayed, until its result.
            (None, Some(tool)) => tool.output.is_none(),
            // A delegation placeholder starts open, as Iced's newCard.
            (None, None) if row.kind == RowKind::Delegation && row.delivery.is_none() => true,
            (None, None) => !row.collapsible(),
        };
        let mut view = Self {
            action: Rc::new(|_, _| {}),
            flashed: false,
            busy: false,
            expanded_edits: HashSet::new(),
            selected_findings: None,
            run_tooltip: String::new(),
            work_summary: None,
            work_open: true,
            in_work: false,
            work_first: false,
            work_last: false,
            hidden_by_work: false,
            work_toggle: Rc::new(|_, _| {}),
            column_width: Some(840.),
            run_summary: None,
            run_live: false,
            run_open: true,
            hidden_by_run: false,
            run_toggle: Rc::new(|_, _| {}),
            appearance: ChatAppearance::default(),
            sent_images: vec![],
            preparing_sent_images: None,
            row,
            text,
            markdown_highlight_theme: copy::assistant_highlight_theme(),
            output_text: None,
            open,
            worker_open,
            sub_open: false,
            sub_text: None,
            work_failed: 0,
            query: String::new(),
            active: None,
            reveal_pending: false,
            highlight_signature: None,
            copied: HashMap::new(),
            index,
            scroller,
            _subscription: subscription,
            hidden_by_turn: false,
            top_gap: 0.,
            visual: None,
            visual_expand: Rc::new(|_, _| {}),
            visual_placements: Default::default(),
            visual_subscription: None,
            queued: None,
            cwd: None,
            output_full: false,
        };
        view.restore_worker_open();
        view.update_output_text(cx);
        view.update_sub_text(cx);
        view.prepare_sent_images(cx);
        view
    }
    fn worker_key(&self) -> Option<&str> {
        self.row
            .delegation
            .as_ref()
            .filter(|card| card.is_worker())?;
        self.row.roster_id.as_deref()
    }
    fn retain_worker_open(&self) {
        if let Some(key) = self.worker_key() {
            self.worker_open
                .borrow_mut()
                .insert(key.to_owned(), self.open);
        }
    }
    fn restore_worker_open(&mut self) {
        if let Some(key) = self.worker_key() {
            let saved = self.worker_open.borrow().get(key).copied();
            if let Some(open) = saved {
                self.open = open;
            }
            if self
                .row
                .delegation
                .as_ref()
                .is_some_and(|card| card.delegation.dismissed_at.is_some())
            {
                self.open = false;
            }
        }
    }
    fn set_row(&mut self, row: Row, cx: &mut Context<Self>) {
        let first_worker = self.row.delegation.is_none()
            && row.delegation.as_ref().is_some_and(|card| card.is_worker());
        let images_changed = self.row.images != row.images;
        // Iced's showEdit replaces the diff view, collapsing Show all.
        if self.row.edits() != row.edits() {
            self.expanded_edits.clear();
        }
        self.text
            .update(cx, |text, cx| text.set_text(&copy::markdown_body(&row), cx));
        if self
            .row
            .delegation
            .as_ref()
            .is_some_and(|card| card.delegation.dismissed_at.is_none())
            && row
                .delegation
                .as_ref()
                .is_some_and(|card| card.delegation.dismissed_at.is_some())
        {
            self.open = false;
            self.retain_worker_open();
        }
        self.row = row;
        if first_worker {
            self.open = false;
            self.restore_worker_open();
        }
        self.update_output_text(cx);
        self.update_sub_text(cx);
        if self.visual.is_none() {
            self.sync_visual(cx);
            if self.visual.is_some() {
                self.scroller.update(cx, |state, cx| {
                    state.remeasure_items(self.index..self.index + 1, cx);
                });
            }
        }
        if images_changed {
            self.prepare_sent_images(cx);
        }
        cx.notify();
    }
    /// A completed html_render result gets its visual reply once. Called
    /// while the list lays the row out, so the caller remeasures.
    fn sync_visual(&mut self, cx: &mut Context<Self>) {
        if self.visual.is_some() || self.row.kind != RowKind::Visual {
            return;
        }
        let Some(request) = self.row.tool.as_ref().and_then(visual::visual_request) else {
            return;
        };
        let (id, light) = (self.row.id, self.appearance.light);
        let expand = self.visual_expand.clone();
        let placements = self.visual_placements.clone();
        let reply =
            cx.new(|cx| visual::VisualReply::new(id, request, light, expand, placements, cx));
        // Expanding moves the reply over the chat; the row gives up its space.
        self.visual_subscription = Some(cx.observe(&reply, |this, _, cx| {
            this.scroller.update(cx, |state, cx| {
                state.remeasure_items(this.index..this.index + 1, cx);
            });
            cx.notify();
        }));
        self.visual = Some(reply);
    }
    /// Iced's `.queued-tag`: the state line and, while queued, the `×`.
    fn render_queued_tag(&self) -> Option<impl IntoElement> {
        let tag = self.queued.as_ref()?;
        let palette = self.appearance.palette();
        let id = tag.id.clone();
        let action = self.action.clone();
        Some(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .whitespace_normal()
                .text_size(px(self.appearance.size(11.)))
                .text_color(rgb(palette.muted))
                .child(tag.label.clone())
                .children(tag.withdraw.map(|enabled| {
                    let selector = format!("withdraw-{id}");
                    Button::new(("withdraw", self.row.id))
                        .debug_selector(move || selector.clone())
                        .xsmall()
                        .label("×")
                        .tooltip(tag.tooltip.clone())
                        .accessibility_label("Withdraw this message")
                        .disabled(!enabled)
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            action(
                                crate::interactions::TranscriptAction::Withdraw {
                                    message_id: id.clone(),
                                },
                                cx,
                            );
                        })
                })),
        )
    }
    fn toggle(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.open = !self.open;
        self.retain_worker_open();
        let opening = self.open;
        self.scroller.update(cx, |state, cx| {
            state.hold_for_toggle(opening, false, cx);
            state.remeasure_items(self.index..self.index + 1, cx);
        });
        cx.notify();
    }
}
impl Render for RowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(visual) = &self.visual
            && visual.read(cx).light != self.appearance.light
        {
            let light = self.appearance.light;
            visual.update(cx, |visual, cx| visual.set_light(light, cx));
        }
        // Iced's `.html-render`: its own block, the reply alone.
        let visual = self
            .visual
            .clone()
            .filter(|visual| !visual.read(cx).expanded);
        if self.hidden_by_turn || self.row.hidden() {
            return div().h(px(0.)).mb(px(0.)).into_any_element();
        }
        if self.row.kind == RowKind::Visual
            || self.hidden_by_work
            || (self.hidden_by_run && self.work_summary.is_none())
        {
            return div()
                .w_full()
                .when_some(self.column_width, |row, width| row.max_w(px(width)))
                .mx_auto()
                .children(visual)
                .into_any_element();
        }
        if self.row.kind == RowKind::FreshStart {
            let palette = self.appearance.palette();
            let action = self.action.clone();
            let path = self.row.body.clone();
            return div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(8.))
                .debug_selector(|| "fresh-start-divider".into())
                .text_color(rgb(palette.muted))
                .text_size(px(self.appearance.size(12.)))
                .child(div().flex_1().h(px(1.)).bg(rgb(palette.border)))
                .child(self.row.title.clone())
                .child(
                    Button::new(("view-chat-notes", self.row.id))
                        .ghost()
                        .h_auto()
                        .label("View notes")
                        .on_click(move |_, _, cx| {
                            action(
                                crate::interactions::TranscriptAction::OpenFile {
                                    path: path.clone().into(),
                                    review: false,
                                    line: None,
                                },
                                cx,
                            )
                        }),
                )
                .child(div().flex_1().h(px(1.)).bg(rgb(palette.border)))
                .into_any_element();
        }
        self.highlight(cx);
        let palette = self.appearance.palette();
        let color = match self.row.kind {
            RowKind::User => palette.user,
            RowKind::Thinking | RowKind::Status => palette.muted,
            RowKind::Warning => palette.warn,
            RowKind::Tool if self.row.tool.as_ref().is_some_and(|tool| tool.is_error) => {
                palette.err
            }
            RowKind::Tool
                if self
                    .row
                    .tool
                    .as_ref()
                    .is_some_and(|tool| tool.output.is_some()) =>
            {
                palette.result
            }
            RowKind::Tool => palette.tool,
            RowKind::Error => palette.err,
            RowKind::Permission | RowKind::Question => palette.warn,
            RowKind::Delegation if self.row.delivery.is_none() => {
                if let Some(run) = &self.row.external_run {
                    if run.state == gitterm_core::chat::external::RunState::Running {
                        palette.accent
                    } else {
                        palette.result
                    }
                } else {
                    self.row.delegation.as_ref().map_or(palette.result, |card| {
                        transcript::card_border(card, palette)
                    })
                }
            }
            RowKind::Worker | RowKind::Delegation => palette.result,
            _ => palette.fg,
        };
        let content = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .when(self.row.kind == RowKind::User, |content| {
                content.px(px(12.)).py(px(8.))
            })
            .when(self.row.kind == RowKind::Thinking, |content| {
                content
                    .mt(px(4.))
                    .pt(px(4.))
                    .pl(px(14.))
                    .border_l_2()
                    .border_color(rgb(palette.border))
            })
            .children((!self.row.images.is_empty()).then(|| self.render_sent_images()))
            .when(self.row.delivery.is_some(), |content| {
                content.pl(px(22.)).pr(px(10.)).pb(px(8.))
            })
            .child(self.copyable_text(cx).when(
                self.row.kind == RowKind::Assistant && self.row.scope.is_empty(),
                |text| {
                    text.style(copy::assistant_style(
                        self.appearance,
                        window.rem_size(),
                        self.markdown_highlight_theme.clone(),
                    ))
                    .blockquote_style(copy::assistant_quote_style(self.appearance))
                    .list_style(copy::assistant_list_style(self.appearance))
                },
            ))
            // Iced's `.user-note` for a relayed prompt's images.
            .when(self.row.relayed_images > 0, |content| {
                content.child(
                    div()
                        .text_size(px(self.appearance.size(11.)))
                        .text_color(rgb(palette.muted))
                        .child(if self.row.relayed_images == 1 {
                            "1 image attached on the sending device".to_string()
                        } else {
                            format!(
                                "{} images attached on the sending device",
                                self.row.relayed_images
                            )
                        }),
                )
            })
            .children(self.render_queued_tag());
        let rendered_title = external::display_title(&self.row);
        let header = div()
            .text_size(px(self.appearance.size(13.)))
            .text_color(rgb(color))
            .child(rendered_title.clone());
        let run_summary = self.run_summary.clone().map(|label| {
            let toggle = self.run_toggle.clone();
            let id = self.row.id;
            Button::new(("tool-run", id))
                .ghost()
                .h_auto()
                .w_full()
                .px_0()
                .mt(px(4.))
                .mb(px(4.))
                .justify_start()
                .debug_selector(move || format!("tool-run-{id}"))
                .flex()
                .items_baseline()
                .gap(px(6.))
                .py(px(2.))
                .cursor_pointer()
                .text_size(px(self.appearance.size(12.5)))
                .text_color(rgb(palette.muted))
                .tooltip(self.run_tooltip.clone())
                // The button centres its content; Iced's summary starts at the left.
                .child(
                    div()
                        .debug_selector(move || format!("tool-run-label-{id}"))
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_baseline()
                        .gap(px(6.))
                        .hover(|style| style.text_color(rgb(palette.fg)))
                        .child(
                            div()
                                .min_w_0()
                                .when(self.run_live, |label| label.text_ellipsis())
                                .child(label),
                        )
                        .child(
                            svg()
                                .data(b"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 12 12'><path d='M2 2 L6 6 L2 10' fill='none' stroke='currentColor' stroke-width='1.5' stroke-linecap='round' stroke-linejoin='round'/></svg>")
                                .with_transformation(Transformation::rotate(radians(if self.run_open {
                                    std::f32::consts::FRAC_PI_2
                                } else {
                                    0.
                                })))
                                .w(px(12.))
                                .h(px(12.)),
                        ),
                )
                .on_click(move |_, _, cx| toggle(id, cx))
                .into_any_element()
        });
        let show_work = self.work_summary.is_none() || self.work_open;
        let show_card = show_work && (self.run_summary.is_none() || self.run_open);
        let work_summary = self.work_summary.clone().map(|label| {
            let toggle = self.work_toggle.clone();
            let id = self.row.id;
            Button::new(("work-fold", id))
                .ghost()
                .h_auto()
                .w_full()
                .px_0()
                .justify_start()
                .debug_selector(move || format!("work-fold-{id}"))
                .flex()
                .gap(px(6.))
                .py(px(2.))
                .cursor_pointer()
                .text_size(px(self.appearance.size(13.)))
                .text_color(rgb(palette.muted))
                .child(
                    div()
                        .debug_selector(move || format!("work-fold-label-{id}"))
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_baseline()
                        .gap(px(6.))
                        .hover(|style| style.text_color(rgb(palette.fg)))
                        .child(label)
                        // Iced's `.tr-failed`.
                        .when(self.work_failed > 0, |summary| {
                            summary.child(
                                div()
                                    .debug_selector(move || format!("work-fold-failed-{id}"))
                                    .text_color(rgb(palette.err))
                                    .child(format!("{} failed", self.work_failed)),
                            )
                        })
                        .child(
                            svg()
                                .data(b"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 12 12'><path d='M2 2 L6 6 L2 10' fill='none' stroke='currentColor' stroke-width='1.5' stroke-linecap='round' stroke-linejoin='round'/></svg>")
                                .with_transformation(Transformation::rotate(radians(if self.work_open {
                                    std::f32::consts::FRAC_PI_2
                                } else {
                                    0.
                                })))
                                .w(px(12.))
                                .h(px(12.)),
                        ),
                )
                .on_click(move |_, _, cx| toggle(id, cx))
        });
        let row =
            div()
                .id(("row", self.row.id))
                .debug_selector({
                    let id = self.row.id;
                    move || format!("transcript-row-{id}")
                })
                .group("chat-row")
                .text_size(px(self.appearance.font_size))
                .text_color(rgb(copy::transcript_text_color(
                    self.appearance,
                    self.row.kind,
                )))
                .font_family(".SystemUIFont")
                .w_full()
                // Iced's bottom margin per block; the next block's smaller
                // top margin collapses into it.
                .mb(px(block_bottom_margin(&self.row)))
                .when(!self.row.scope.is_empty(), |view| {
                    view.ml(px(18.))
                        .border_l_2()
                        .border_color(rgb(palette.border))
                })
                .when(self.row.delivery.is_some(), |view| {
                    let id = self.row.id;
                    view.debug_selector(move || format!("delivery-card-{id}"))
                })
                // Iced's `details.dlg` and `.delivery`: margin 8px 0, the top
                // collapsing into the block above (`top_gap`), the bottom
                // being the card's own `block_bottom_margin`.
                .mt(px(self.top_gap))
                .when(self.row.kind == RowKind::User, |view| {
                    view.w_auto()
                        .max_w(gpui::relative(0.85))
                        .self_end()
                        .bg(rgb(palette.block))
                        .border_1()
                        .border_color(rgb(palette.border))
                        .rounded(px(10.))
                })
                // Iced's `.user-msg.queued` / `.unsent`: dashed and muted.
                .when_some(self.queued.as_ref(), |view, tag| {
                    view.border_dashed()
                        .text_color(rgb(palette.muted))
                        .when(tag.withdraw.is_none(), |view| view.opacity(0.7))
                })
                .when(
                    matches!(
                        self.row.kind,
                        RowKind::Permission | RowKind::Question | RowKind::Delegation
                    ),
                    |view| {
                        view.bg(rgb(palette.base))
                            .border_1()
                            .border_l_3()
                            .border_color(rgb(color))
                            .rounded(px(6.))
                    },
                )
                // Delivery and delegation cards: a neutral 1px border with a
                // 3px left edge in the card's state colour (`color`). Insets
                // are from the padding box, so the edge reaches back over the
                // border; drawn as a left border it follows the 6px corners.
                .when(self.row.kind == RowKind::Delegation, |row| {
                    let id = self.row.id;
                    row.relative().border_color(rgb(palette.border)).child(
                        div()
                            .debug_selector(move || format!("card-edge-{id}"))
                            .absolute()
                            .left(px(-3.))
                            .top(px(-1.))
                            .bottom(px(-1.))
                            .w(px(12.))
                            .rounded_tl(px(6.))
                            .rounded_bl(px(6.))
                            .border_l_3()
                            .border_color(rgb(color)),
                    )
                })
                // Iced's `.flash`: a 1px accent outline; a tool card draws its own.
                .when(self.flashed && self.row.kind != RowKind::Tool, |row| {
                    row.relative().child(flash_outline(
                        self.row.id,
                        [1., 1., 1., 3.],
                        6.,
                        palette.accent,
                    ))
                })
                // Iced's `title`: a reconnect notice's error.
                .when_some(self.row.tooltip.clone(), |row, tip| {
                    row.tooltip(move |window, cx| {
                        gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                    })
                })
                .when(self.in_work, |row| {
                    row.mb(px(if self.work_last { 8. } else { 0. }))
                })
                .children(run_summary)
                .when(show_card, |row| {
                    row.child(if self.row.delegation.is_some() {
                        self.render_delegation(cx).into_any_element()
                    } else if self.row.kind == RowKind::Tool {
                        self.render_tool(cx)
                    } else if self.row.collapsible() {
                        div()
                            .when(self.row.kind == RowKind::Tool, |card| {
                                card.bg(rgb(palette.base))
                                    .border_1()
                                    .border_l_3()
                                    .border_color(rgb(color))
                                    .rounded(px(6.))
                                    .px(px(10.))
                                    .py(px(5.))
                            })
                            .child(
                                Collapsible::new()
                                    .open(self.open)
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .child(
                                                Button::new("fold")
                                                    .ghost()
                                                    .h_auto()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .p_0()
                                                    .justify_start()
                                                    .debug_selector(move || "row-fold".into())
                                                    .flex()
                                                    .justify_start()
                                                    .cursor_pointer()
                                                    .text_size(px(self.appearance.size(13.)))
                                                    .text_color(rgb(color))
                                                    .when(
                                                        self.row.kind == RowKind::Thinking,
                                                        |row| row.italic(),
                                                    )
                                                    .when(self.row.delivery.is_none(), |header| {
                                                        let id = self.row.id;
                                                        header.child(
                                                            div()
                                                                .debug_selector(move || {
                                                                    format!("row-fold-label-{id}")
                                                                })
                                                                .flex_1()
                                                                .min_w_0()
                                                                .text_ellipsis()
                                                                .child(format!(
                                                                    "{} {}",
                                                                    if self.open {
                                                                        "▾"
                                                                    } else {
                                                                        "▸"
                                                                    },
                                                                    rendered_title
                                                                )),
                                                        )
                                                    })
                                                    .when_some(
                                                        self.row.delivery.as_ref(),
                                                        |header, delivery| {
                                                            header
                                                    .px(px(10.))
                                                    .py(px(6.))
                                                    .gap(px(8.))
                                                    .items_baseline()
                                                    .child(
                                                        div()
                                                            .text_color(rgb(palette.muted))
                                                            .text_size(px(self
                                                                .appearance
                                                                .size(10.)))
                                                            .child(if self.open {
                                                                "▾"
                                                            } else {
                                                                "▸"
                                                            }),
                                                    )
                                                    // Iced's `.delivery-kind`, then its id inline.
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .whitespace_normal()
                                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                                            .child(delivery.header.clone()),
                                                    )
                                                    .when(
                                                        !delivery.delegation_id.is_empty(),
                                                        |header| {
                                                            header.child(
                                                                div()
                                                                    .flex_shrink_0()
                                                                    .font_family("Menlo")
                                                                    .text_size(px(self
                                                                        .appearance
                                                                        .size(11.)))
                                                                    .text_color(rgb(palette.muted))
                                                                    .child(
                                                                        delivery
                                                                            .delegation_id
                                                                            .clone(),
                                                                    ),
                                                            )
                                                        },
                                                    )
                                                        },
                                                    )
                                                    .on_click(cx.listener(Self::toggle)),
                                            )
                                            .children(self.row.edits().first().map(|edit| {
                                                let action = self.action.clone();
                                                let path = std::path::PathBuf::from(&edit.path);
                                                Button::new("edit-review")
                                                    .ghost()
                                                    .small()
                                                    .label("Review")
                                                    .debug_selector({
                                                        let id = self.row.id;
                                                        move || format!("edit-review-{id}")
                                                    })
                                                    .tooltip(format!(
                                                        "Open {} in the review pane",
                                                        edit.path
                                                    ))
                                                    .on_click(move |_, _, cx| {
                                                        cx.stop_propagation();
                                                        action(
                                        crate::interactions::TranscriptAction::OpenFile {
                                            path: path.clone(),
                                            review: true, line: None,
                                        },
                                        cx,
                                    );
                                                    })
                                            })),
                                    )
                                    .content(content),
                            )
                            .into_any_element()
                    } else if self.row.kind == RowKind::Error {
                        // Iced's `.error-block`.
                        div()
                            .px(px(10.))
                            .py(px(8.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(palette.err))
                            .bg(gpui::rgba((palette.err << 8) | 0x14))
                            .child(content)
                            .into_any_element()
                    } else if let RowKind::Legacy(block) = self.row.kind {
                        self.render_legacy(block, content)
                    } else {
                        div()
                            .when(
                                !matches!(
                                    self.row.kind,
                                    RowKind::Assistant
                                        | RowKind::User
                                        | RowKind::Status
                                        | RowKind::Warning
                                ),
                                |row| row.child(header),
                            )
                            .child(content)
                            .into_any_element()
                    })
                })
                .into_any_element();
        let id = self.row.id;
        let work_summary = work_summary.map(|header| {
            div()
                .debug_selector(move || format!("work-fold-margin-{id}"))
                .mt(px(4.))
                .mb_0()
                .child(header)
        });
        // Iced's `.tf-body`: one bordered column, so each row's gap sits inside it.
        let row = if self.in_work {
            div()
                .debug_selector(move || format!("work-body-{id}"))
                .mt(px(if self.work_first { 4. } else { 0. }))
                .mb(px(if self.work_last { 2. } else { 0. }))
                .pl(px(12.))
                .border_l_2()
                .border_color(rgb(palette.border))
                .child(row)
                .into_any_element()
        } else {
            row.into_any_element()
        };
        div()
            .w_full()
            .when_some(self.column_width, |row, width| row.max_w(px(width)))
            .mx_auto()
            // A user row needs a flex cross-axis so its auto width can fit its
            // contents while `self_end` holds the bubble against the right edge.
            .when(self.row.kind == RowKind::User, |row| row.flex().flex_col())
            .children(work_summary)
            .when(show_work, |outer| outer.child(row))
            .children(visual)
            .into_any_element()
    }
}

/// Iced's `outline: 1px solid var(--accent)`: drawn over the card, so the
/// layout does not move. An absolute child is placed from the padding box,
/// so `border` is the card's border widths (top, right, bottom, left).
fn flash_outline(id: u64, border: [f32; 4], radius: f32, color: u32) -> gpui::Div {
    let [top, right, bottom, left] = border.map(|width| px(-(width + 1.)));
    div()
        .debug_selector(move || format!("flash-outline-{id}"))
        .absolute()
        .top(top)
        .right(right)
        .bottom(bottom)
        .left(left)
        .rounded(px(radius + 1.))
        .border_1()
        .border_color(rgb(color))
}

/// Iced's bottom margin per block; the next block's smaller top margin
/// collapses into it.
fn block_bottom_margin(row: &Row) -> f32 {
    if row.delivery.is_some() || row.delegation.is_some() {
        return 8.;
    }
    match row.kind {
        RowKind::User => 12.,
        RowKind::Thinking | RowKind::Legacy(_) => 8.,
        RowKind::Tool | RowKind::Error | RowKind::Status | RowKind::Warning => 6.,
        _ => 10.,
    }
}

impl ChatView {
    /// CSS top margins collapse into the preceding visible block's bottom
    /// margin: only the excess is left, all of it with nothing above.
    fn block_top_gap(&self, index: usize) -> f32 {
        let row = &self.model.rows[index];
        let top = if row.delivery.is_some() || row.delegation.is_some() {
            8.
        } else if row.kind == RowKind::Assistant && row.scope.is_empty() {
            6.
        } else {
            return 0.;
        };
        self.model.rows[..index]
            .iter()
            .rev()
            .find(|previous| !previous.hidden())
            .map_or(top, |previous| {
                (top - block_bottom_margin(previous)).max(0.)
            })
    }
    fn sync_block_gaps(&mut self, cx: &mut Context<Self>) {
        for index in 0..self.row_views.len() {
            let Some(view) = self.row_views[index].clone() else {
                continue;
            };
            let gap = self.block_top_gap(index);
            if view.read(cx).top_gap != gap {
                view.update(cx, |view, cx| {
                    view.top_gap = gap;
                    cx.notify();
                });
                self.scroller.update(cx, |state, cx| {
                    _ = state.remeasure_items(index..index + 1, cx)
                });
            }
        }
    }
}

/// The markdown a row's text view shows. A delegation card draws its
/// other blocks itself (Iced's `.dlg-body` classes); only its report is
/// markdown. `row.body` stays the whole card, for find and copy.
fn display_body(row: &Row) -> String {
    if let Some(tool) = &row.tool {
        // The input `<pre>`; an edit card shows its diff instead.
        let input = crate::model::tool_input_text(tool);
        return if input.is_empty() || !row.edits().is_empty() {
            String::new()
        } else {
            crate::model::code(&input, "json")
        };
    }
    row.delegation
        .as_ref()
        .map_or_else(|| row.body.clone(), |card| card.report())
}

fn running_after(entry: &Entry, previous: bool) -> bool {
    match entry {
        Entry::Harness(HarnessEvent::TurnStarted { .. }) => true,
        Entry::Harness(
            HarnessEvent::TurnCompleted { .. }
            | HarnessEvent::ProcessExited { .. }
            | HarnessEvent::ConversationReset { .. }
            | HarnessEvent::FreshStartDivider { .. }
            | HarnessEvent::RemoteDisconnected { .. },
        ) => false,
        Entry::Harness(HarnessEvent::HistoryReplayed { entries }) => {
            entries.iter().fold(previous, |running, entry| {
                running_after(
                    &match entry {
                        gitterm_core::harness::transcript::TranscriptEntry::UserPrompt(text) => {
                            Entry::UserPrompt(text.clone())
                        }
                        gitterm_core::harness::transcript::TranscriptEntry::Harness(event) => {
                            Entry::Harness(event.clone())
                        }
                    },
                    running,
                )
            })
        }
        _ => previous,
    }
}

#[cfg(test)]
mod batch_tests;
#[cfg(test)]
mod fold_tests;
#[cfg(test)]
mod polish_tests;
#[cfg(test)]
mod row_tests;
#[cfg(test)]
mod tests;

/// A stable layout boundary for the expensive transcript. Real ChatView
/// changes invalidate it explicitly; composer and roster clock ticks do not.
struct TranscriptSurface(gpui::WeakEntity<ChatView>);
impl Render for TranscriptSurface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.0
            .update(cx, |view, cx| view.render_transcript(window, cx))
            .unwrap_or_else(|_| div().into_any_element())
    }
}
impl ChatView {
    fn render_transcript(&mut self, _: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        #[cfg(test)]
        perf::TRANSCRIPTS.set(perf::TRANSCRIPTS.get() + 1);
        let palette = self.appearance.palette();
        let copy_owner = cx.entity().downgrade();
        div()
            .debug_selector(|| "chat-transcript".into())
            .relative()
            .size_full()
            .bg(rgb(palette.alt))
            .rounded(px(8.))
            .child(self.visual_placements.begin())
            .child(self.messages(cx))
            .context_menu(move |menu, window, cx| {
                Self::selection_menu(copy_owner.clone(), menu, window, cx)
            })
            // Iced's `#jump`: a small button over the transcript's
            // bottom-right corner; the transcript keeps its height.
            .when(!self.scroller.read(cx).is_following_tail(), |view| {
                view.child(
                    Button::new("new-messages")
                        .absolute()
                        .right(px(18.))
                        .bottom(px(12.))
                        .h_auto()
                        .px(px(10.))
                        .py(px(4.))
                        .rounded(px(12.))
                        .line_height(gpui::relative(1.2))
                        // Button's own label is a fixed `text_sm`; Iced's is 12/14.
                        .accessibility_label("↓ Latest")
                        .child(
                            div()
                                .text_size(px(self.appearance.size(12.)))
                                .child("↓ Latest"),
                        )
                        .debug_selector(|| "chat-latest".into())
                        .on_click(cx.listener(|this, _, _, cx| this.jump(cx))),
                )
            })
            .into_any_element()
    }
}
