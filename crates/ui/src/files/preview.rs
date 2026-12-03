use std::{
    collections::{HashMap, HashSet, VecDeque},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, App, Context, Entity, Focusable as _, HighlightStyle, ListAlignment,
    ListSizingBehavior, ListState, Render, ScrollHandle, SharedString, Subscription, Task, Window, div,
    font, list, prelude::*, px,
};
use gpui_base::input::{RopeExt as _, TextDecoration, TextDecorationCollection};
use mast_proto::{
    ReadWorkspaceFileRequest, WorkspaceReadOnlyReason, WriteWorkspaceFileOutcome,
    WriteWorkspaceFileRequest,
};

use super::{
    FilesCloseDisposition, FilesEvent, FilesSurface,
    client::{FilesRequestContext, WorkspaceFilesClient},
    document::{DocumentKey, DocumentPhase, FileDocument},
    toolbar, toolbar_button,
};
use crate::{
    comments::{self, ReviewComment},
    composer::{ComposerInput, ComposerInputEvent},
    icons::{self, icon},
    syntax_cache::{DocumentHighlightKey, SyntaxHighlightCache},
    theme::Theme,
};

const PREVIEW_LINE_HEIGHT: f32 = 20.0;
/// One shared `code_font_size` setting drives two surfaces in this file that
/// never agreed on a size: the editable editor and the plain preview. Each
/// scales off its own baseline so the default setting reproduces the size that
/// surface always had, and a user-chosen size moves both while keeping their
/// proportions.
const EDITOR_TEXT_SIZE: f32 = 13.0;
const PREVIEW_TEXT_SIZE: f32 = 11.5;
const EDITOR_TEXT_SIZE_RATIO: f32 = EDITOR_TEXT_SIZE / crate::typography::CODE_FONT_SIZE_DEFAULT;
const PREVIEW_TEXT_SIZE_RATIO: f32 = PREVIEW_TEXT_SIZE / crate::typography::CODE_FONT_SIZE_DEFAULT;
const PREVIEW_LINE_HEIGHT_RATIO: f32 = PREVIEW_LINE_HEIGHT / PREVIEW_TEXT_SIZE;
const EDITOR_COMMENT_CARD_WIDTH: f32 = 320.0;
const EDITOR_COMMENT_CARD_MARGIN: f32 = 8.0;

/// Convert a 1-based line/column target into a UTF-8 byte offset accepted by
/// the editor, clamping gracefully when an agent cites stale source.
fn source_location_offset(text: &str, line: u32, column: Option<u32>) -> usize {
    let mut line_start = 0usize;
    for _ in 1..line.max(1) {
        let Some(next) = text[line_start..].find('\n') else {
            return text.len();
        };
        line_start += next + 1;
    }
    let line_end = text[line_start..]
        .find('\n')
        .map(|offset| line_start + offset)
        .unwrap_or(text.len());
    let wanted = column.unwrap_or(1).max(1).saturating_sub(1) as usize;
    text[line_start..line_end]
        .char_indices()
        .nth(wanted)
        .map(|(offset, _)| line_start + offset)
        .unwrap_or(line_end)
}
const EDITOR_COMMENT_CARD_MIN_ANCHORED_WIDTH: f32 = 220.0;
const EDITOR_COMMENT_DRAFT_HEIGHT: f32 = 92.0;
// A read response is capped at 8 MiB and editable files at 1 MiB. The byte
// budget bounds large previews while the entry cap bounds many tiny editors.
// Protected documents may exceed either limit rather than risk losing work.
const MAX_RETAINED_DOCUMENTS: usize = 16;
const MAX_RETAINED_DOCUMENT_BYTES: usize = 32 * 1024 * 1024;

struct HighlightedFile {
    content_hash: String,
    document: Arc<mast_syntax::HighlightedDocument>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommentAnchorEdge {
    Start,
    End,
}

struct EditorCommentAnchor {
    range: TextDecorationCollection,
    edge: CommentAnchorEdge,
}

struct EditorCommentDraft {
    editing_id: Option<String>,
    key: String,
    path: String,
    line: u32,
    input: Entity<ComposerInput>,
    _events: Subscription,
}

pub(super) struct EditorOverlayRow {
    pub(super) line: u32,
    pub(super) top: f32,
}

pub(super) struct EditorOverlayLayout {
    pub(super) gutter_width: f32,
    pub(super) line_height: f32,
    pub(super) viewport_width: f32,
    pub(super) viewport_height: f32,
    pub(super) rows: Vec<EditorOverlayRow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReloadDecision {
    ReloadNow,
    AwaitDiscardConfirmation,
}

pub(super) struct FilePreviewState {
    images_visible: bool,
    pub(super) documents: HashMap<String, FileDocument>,
    document_recency: VecDeque<String>,
    pub(super) active: Option<String>,
    highlights: HashMap<String, HighlightedFile>,
    syntax_cache: SyntaxHighlightCache,
    pub(super) list: ListState,
    horizontal_scroll: ScrollHandle,
    word_wrap: bool,
    editor_font_size: f32,
    autosave_enabled: bool,
    autosave_delay_ms: u64,
    reload_confirmation: Option<String>,
    close_requested: bool,
    comment_anchors: HashMap<String, HashMap<String, EditorCommentAnchor>>,
    comment_draft: Option<EditorCommentDraft>,
    active_comment: Option<String>,
    typography_generation: u32,
    outline_open: bool,
    outline_path: Option<String>,
    outline_symbols: Vec<mast_syntax::symbols::Symbol>,
    outline_list: ListState,
    outline_task: Option<Task<()>>,
}

impl FilePreviewState {
    pub(super) fn new(
        autosave_enabled: bool,
        autosave_delay_ms: u64,
        word_wrap: bool,
        editor_font_size: f32,
    ) -> Self {
        Self {
            images_visible: true,
            documents: HashMap::new(),
            document_recency: VecDeque::new(),
            active: None,
            highlights: HashMap::new(),
            syntax_cache: SyntaxHighlightCache::default(),
            list: ListState::new(0, ListAlignment::Top, px(520.0)),
            horizontal_scroll: ScrollHandle::new(),
            word_wrap,
            editor_font_size,
            autosave_enabled,
            autosave_delay_ms,
            reload_confirmation: None,
            close_requested: false,
            comment_anchors: HashMap::new(),
            comment_draft: None,
            active_comment: None,
            typography_generation: 0,
            outline_open: false,
            outline_path: None,
            outline_symbols: Vec::new(),
            outline_list: ListState::new(0, ListAlignment::Top, px(180.0)),
            outline_task: None,
        }
    }

    pub(super) fn show_source_for(&mut self, path: &str) {
        if let Some(document) = self.documents.get_mut(path) {
            document.show_markdown = false;
        }
    }

    pub(super) fn reset(&mut self) {
        self.documents.clear();
        self.document_recency.clear();
        self.active = None;
        self.highlights.clear();
        self.list.reset(0);
        self.reload_confirmation = None;
        self.close_requested = false;
        self.comment_anchors.clear();
        self.comment_draft = None;
        self.active_comment = None;
        self.outline_open = false;
        self.outline_path = None;
        self.outline_symbols.clear();
        self.outline_task = None;
    }

    pub(super) fn has_active(&self) -> bool {
        self.active.is_some()
    }

    fn touch_document(&mut self, path: &str) {
        self.document_recency.retain(|candidate| candidate != path);
        self.document_recency.push_back(path.to_string());
    }

    fn retained_document_bytes(&self) -> usize {
        let documents = self.documents.values().fold(0usize, |total, document| {
            total.saturating_add(document.estimated_retained_bytes())
        });
        self.highlights
            .values()
            .fold(documents, |total, highlight| {
                total.saturating_add(estimated_highlighted_file_bytes(highlight))
            })
    }

    fn document_is_evictable(&self, path: &str, protected_paths: &HashSet<String>) -> bool {
        if self.active.as_deref() == Some(path)
            || self.reload_confirmation.as_deref() == Some(path)
            || self
                .comment_draft
                .as_ref()
                .is_some_and(|draft| draft.path == path)
            || protected_paths.contains(path)
        {
            return false;
        }
        self.documents.get(path).is_some_and(|document| {
            !document.is_dirty()
                && matches!(
                    document.phase,
                    DocumentPhase::Ready
                        | DocumentPhase::ReadOnly(_)
                        | DocumentPhase::Error(_)
                        | DocumentPhase::DeletedOnDisk
                )
                && document.read_task.is_none()
                && document.highlight_task.is_none()
                && document.autosave_task.is_none()
                && document.save_task.is_none()
                && document.reconcile_task.is_none()
                && document.pending_save.is_none()
                && document.pending_external_reload.is_none()
                && !document.reconcile_after_save
                && !document.review_comment_flush_pending
        })
    }

    fn evict_document(&mut self, path: &str) -> bool {
        if self.documents.remove(path).is_none() {
            return false;
        }
        self.document_recency.retain(|candidate| candidate != path);
        self.highlights.remove(path);
        if let Some(anchors) = self.comment_anchors.remove(path)
            && self
                .active_comment
                .as_ref()
                .is_some_and(|id| anchors.contains_key(id))
        {
            self.active_comment = None;
        }
        true
    }

    fn trim_document_cache(&mut self, protected_paths: &HashSet<String>) -> Vec<String> {
        self.trim_document_cache_to(
            protected_paths,
            MAX_RETAINED_DOCUMENTS,
            MAX_RETAINED_DOCUMENT_BYTES,
        )
    }

    fn trim_document_cache_to(
        &mut self,
        protected_paths: &HashSet<String>,
        max_documents: usize,
        max_bytes: usize,
    ) -> Vec<String> {
        let mut evicted = Vec::new();
        while self.documents.len() > max_documents || self.retained_document_bytes() > max_bytes {
            let candidate = self
                .document_recency
                .iter()
                .find(|path| self.document_is_evictable(path, protected_paths))
                .cloned()
                .or_else(|| {
                    self.documents
                        .keys()
                        .find(|path| self.document_is_evictable(path, protected_paths))
                        .cloned()
                });
            let Some(candidate) = candidate else {
                break;
            };
            if self.evict_document(&candidate) {
                evicted.push(candidate);
            }
        }
        evicted
    }

    fn word_wrap(&self) -> bool {
        self.word_wrap
    }

    /// Row height for plain (non-editable) preview lines. The list's
    /// uniform-height hint and the painted rows must both read it from here: a
    /// fixed 20 px row clips glyphs at larger code sizes, and a hint that
    /// disagrees with the painted row desyncs the virtualized measurements.
    fn line_height(&self) -> gpui::Pixels {
        px((self.preview_text_size() * PREVIEW_LINE_HEIGHT_RATIO).max(PREVIEW_LINE_HEIGHT))
    }

    /// Text size of the editable editor.
    fn editor_text_size(&self) -> f32 {
        crate::typography::clamp_font_size(self.editor_font_size * EDITOR_TEXT_SIZE_RATIO)
    }

    /// Text size of the plain (non-editable) preview rows.
    fn preview_text_size(&self) -> f32 {
        crate::typography::clamp_font_size(self.editor_font_size * PREVIEW_TEXT_SIZE_RATIO)
    }

    pub(super) fn set_editor_font_size(&mut self, editor_font_size: f32) {
        self.editor_font_size = editor_font_size;
    }

    pub(super) fn set_autosave_delay_ms(&mut self, delay_ms: u64) -> Vec<String> {
        self.autosave_delay_ms = delay_ms;
        let mut pending = Vec::new();
        for (path, document) in &mut self.documents {
            document.autosave_task = None;
            if self.autosave_enabled && document.can_autosave() {
                pending.push(path.clone());
            }
        }
        pending
    }

    pub(super) fn set_autosave_enabled(&mut self, enabled: bool) -> Vec<String> {
        self.autosave_enabled = enabled;
        let mut pending = Vec::new();
        for (path, document) in &mut self.documents {
            document.autosave_task = None;
            if enabled && document.can_autosave() {
                pending.push(path.clone());
            }
        }
        pending
    }

    pub(super) fn has_unsaved_changes(&self) -> bool {
        self.documents.values().any(FileDocument::is_dirty)
    }

    pub(super) fn dirty_paths(&self) -> Vec<String> {
        self.documents
            .iter()
            .filter(|(_, document)| document.is_dirty())
            .map(|(path, _)| path.clone())
            .collect()
    }

    pub(super) fn cancel_autosaves(&mut self) {
        for document in self.documents.values_mut() {
            document.autosave_task = None;
        }
    }

    fn request_reload(&mut self, path: &str) -> ReloadDecision {
        let Some(document) = self.documents.get_mut(path) else {
            return ReloadDecision::ReloadNow;
        };
        if !document.is_dirty() {
            self.reload_confirmation = None;
            return ReloadDecision::ReloadNow;
        }

        // A destructive reload must remain pending until the user explicitly
        // confirms it. Pause delayed autosave so it cannot race the choice.
        document.autosave_task = None;
        self.reload_confirmation = Some(path.to_string());
        ReloadDecision::AwaitDiscardConfirmation
    }

    fn autosave_paused_for_reload(&self, path: &str) -> bool {
        self.reload_confirmation.as_deref() == Some(path)
    }
}

fn estimated_highlighted_file_bytes(highlight: &HighlightedFile) -> usize {
    let document = &highlight.document;
    std::mem::size_of::<HighlightedFile>()
        .saturating_add(highlight.content_hash.capacity())
        .saturating_add(
            document
                .lines
                .capacity()
                .saturating_mul(std::mem::size_of::<Vec<mast_syntax::HighlightSpan>>()),
        )
        .saturating_add(document.lines.iter().fold(0usize, |total, line| {
            total.saturating_add(
                line.capacity()
                    .saturating_mul(std::mem::size_of::<mast_syntax::HighlightSpan>()),
            )
        }))
}

fn document_key(context: &FilesRequestContext, path: String) -> DocumentKey {
    DocumentKey {
        chat_id: context.target.chat_id.clone().unwrap_or_default(),
        checkout_id: context.checkout_id.clone(),
        path,
    }
}

fn document_blocks_lifecycle(document: &FileDocument) -> bool {
    document.is_dirty()
        && matches!(
            document.phase,
            DocumentPhase::SaveFailed(_)
                | DocumentPhase::Conflict { .. }
                | DocumentPhase::ExternallyModified { .. }
                | DocumentPhase::DeletedOnDisk
        )
}

fn document_finishes_review_comment_flush(document: &FileDocument) -> bool {
    (!document.is_dirty() && matches!(document.phase, DocumentPhase::Ready))
        || matches!(
            document.phase,
            DocumentPhase::SaveFailed(_) | DocumentPhase::Conflict { .. }
        )
}

fn comment_anchor_range(
    text: &gpui_base::input::Rope,
    line: u32,
) -> Option<(std::ops::Range<usize>, CommentAnchorEdge)> {
    let line = line.saturating_sub(1) as usize;
    if line >= text.lines_len() {
        return None;
    }
    let start = text.line_start_offset(line);
    let end = if line + 1 < text.lines_len() {
        text.line_start_offset(line + 1)
    } else {
        text.len()
    };
    if start < end {
        Some((start..end, CommentAnchorEdge::Start))
    } else if start > 0 {
        // The trailing empty line has no byte of its own. Track the newline
        // immediately before it and resolve the anchor from the range's end.
        Some((start - 1..start, CommentAnchorEdge::End))
    } else {
        None
    }
}

fn tracked_comment_line(
    text: &gpui_base::input::Rope,
    range: &std::ops::Range<usize>,
    edge: CommentAnchorEdge,
) -> u32 {
    let offset = match edge {
        CommentAnchorEdge::Start => range.start,
        CommentAnchorEdge::End => range.end,
    }
    .min(text.len());
    (text.offset_to_point(offset).row + 1) as u32
}

pub(super) fn editor_overlay_layout(editor: &super::editor::FileEditorState) -> Option<EditorOverlayLayout> {
    let visible = editor.visible_row_range()?;
    let input_bounds = editor.input_bounds();
    let text_bounds = editor.text_bounds()?;
    let line_height = f32::from(editor.line_height()?);
    let text = editor.text();
    let mut rows = Vec::with_capacity(visible.len());
    let mut gutter_width = None;
    for line in visible {
        if line >= text.lines_len() {
            continue;
        }
        let offset = text.line_start_offset(line);
        let Some(bounds) = editor.range_to_bounds(&(offset..offset)) else {
            continue;
        };
        gutter_width.get_or_insert_with(|| {
            f32::from(bounds.origin.x - text_bounds.origin.x).clamp(24.0, 64.0)
        });
        rows.push(EditorOverlayRow {
            line: (line + 1) as u32,
            top: f32::from(bounds.origin.y - input_bounds.origin.y),
        });
    }
    Some(EditorOverlayLayout {
        gutter_width: gutter_width.unwrap_or(36.0),
        line_height,
        viewport_width: f32::from(input_bounds.size.width),
        viewport_height: f32::from(input_bounds.size.height),
        rows,
    })
}

fn file_highlight_result_is_current(
    document: &FileDocument,
    document_key: &DocumentKey,
    generation: u64,
    revision: u64,
    content_hash: &str,
) -> bool {
    document.accepts(document_key, generation)
        && document.revision == revision
        && document.content_hash() == Some(content_hash)
}

fn renamed_document_path(path: &str, old_path: &str, new_path: &str) -> Option<String> {
    if path == old_path {
        Some(new_path.to_string())
    } else {
        path.strip_prefix(&format!("{old_path}/"))
            .map(|suffix| format!("{new_path}/{suffix}"))
    }
}

fn path_is_same_or_descendant(path: &str, ancestor: &str) -> bool {
    path == ancestor || path.starts_with(&format!("{ancestor}/"))
}

pub(super) struct FileEditorTooltip {
    pub(super) text: SharedString,
}

impl Render for FileEditorTooltip {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx);
        crate::components::file_editor_tooltip(self.text.clone(), theme)
    }
}

impl FilesSurface {
    #[cfg(feature = "snapshot")]
    pub(crate) fn fixture_file_outline(&mut self, cx: &mut Context<Self>) {
        let path = "src/review.rs";
        let source = "struct Review {\n    complete: bool,\n}\n\nimpl Review {\n    fn finish(&mut self) {\n        self.complete = true;\n    }\n}\n\nfn inspect(review: &Review) {\n    println!(\"{}\", review.complete);\n}\n";
        let mut document = FileDocument::loading(DocumentKey { chat_id: self.chat_id.clone(), checkout_id: Some("fixture".into()), path: path.into() });
        document.set_loaded(mast_proto::WorkspaceFileText { checkout_id: "fixture".into(), path: path.into(), text: Some(source.into()), content_hash: Some("fixture".into()), size: source.len() as u64, modified_at: None, encoding: mast_proto::WorkspaceTextEncoding::Utf8, line_ending: Some(mast_proto::WorkspaceLineEnding::Lf), read_only_reason: None, truncated: false });
        self.preview.active = Some(path.into());
        self.preview.documents.insert(path.into(), document);
        self.preview.outline_symbols = mast_syntax::symbols::extract(source, path, 100);
        self.preview.outline_list.reset_with_uniform_height(self.preview.outline_symbols.len(), px(28.0));
        self.preview.outline_open = true;
        cx.notify();
    }

    #[cfg(feature = "snapshot")]
    pub(crate) fn fixture_close_outline(&mut self) {
        self.preview.outline_open = false;
    }

    pub(crate) fn current_code_line(&self, cx: &App) -> u32 {
        if let Some((line, _)) = self.pending_editor_location { return line; }
        let Some(editor) = self.preview.active.as_ref().and_then(|path| self.preview.documents.get(path)).and_then(|document| document.editor.as_ref()) else { return u32::try_from(self.preview.list.logical_scroll_top().item_ix).unwrap_or(u32::MAX - 1).saturating_add(1); };
        let editor = editor.read(cx);
        let text = editor.value();
        let offset = editor.selected_range().start.min(text.len());
        u32::try_from(text.as_bytes()[..offset].iter().filter(|&&byte| byte == b'\n').count()).unwrap_or(u32::MAX - 1).saturating_add(1)
    }

    pub(crate) fn record_code_jump(&self, line: u32, cx: &mut Context<Self>) {
        if let Some(path) = self.preview.active.clone() {
            cx.emit(FilesEvent::Jumped { path, from_line: self.current_code_line(cx), line });
        }
    }

    pub(crate) fn editor_is_focused(&self, window: &Window, cx: &App) -> bool {
        self.preview
            .active
            .as_deref()
            .and_then(|path| self.preview.documents.get(path))
            .is_some_and(|document| {
                document
                    .editor
                    .as_ref()
                    .is_some_and(|editor| editor.focus_handle(cx).contains_focused(window, cx))
                    || document
                        .markdown
                        .as_ref()
                        .is_some_and(|view| view.read(cx).focus.contains_focused(window, cx))
                    || (!document.show_markdown && document.editor.is_none() && self.tree_focus.contains_focused(window, cx))
            })
    }
    #[cfg(test)]
    pub(crate) fn test_images_visible(&self) -> bool {
        self.preview.images_visible
    }

    pub(crate) fn suspend_images(&mut self, cx: &mut Context<Self>) {
        if !self.preview.images_visible {
            return;
        }
        self.preview.images_visible = false;
        for document in self.preview.documents.values() {
            if let Some(view) = &document.image {
                view.update(cx, |view, cx| view.suspend(cx));
            }
        }
    }

    pub(crate) fn focus_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(view) = self
            .preview
            .active
            .as_ref()
            .and_then(|path| self.preview.documents.get(path))
            .and_then(|d| d.image.clone())
        {
            let focus = view.read(cx).focus.clone();
            window.defer(cx, move |window, cx| focus.focus(window, cx));
            return;
        }
        if let Some(view) = self
            .preview
            .active
            .as_ref()
            .and_then(|path| self.preview.documents.get(path))
            .filter(|d| d.show_markdown)
            .and_then(|d| d.markdown.clone())
        {
            let focus = view.read(cx).focus.clone();
            window.defer(cx, move |window, cx| focus.focus(window, cx));
            return;
        }
        let Some(editor) = self
            .preview
            .active
            .as_deref()
            .and_then(|path| self.preview.documents.get(path))
            .and_then(|document| document.editor.clone())
        else {
            let focus = self.tree_focus.clone();
            window.defer(cx, move |window, cx| focus.focus(window, cx));
            return;
        };
        let focus = editor.focus_handle(cx);
        // Tab activation remounts this surface after the click handler returns.
        window.defer(cx, move |window, cx| focus.focus(window, cx));
    }

    fn toggle_word_wrap(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let word_wrap = !self.preview.word_wrap;
        cx.emit(FilesEvent::WordWrapChanged(word_wrap));
    }

    pub(super) fn apply_word_wrap(
        &mut self,
        word_wrap: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.preview.word_wrap == word_wrap {
            return;
        }
        self.preview.word_wrap = word_wrap;
        self.preview.list.remeasure();
        let editors = self
            .preview
            .documents
            .values()
            .filter_map(|document| document.editor.clone())
            .collect::<Vec<_>>();
        for editor in editors {
            editor.update(cx, |state, cx| state.set_soft_wrap(word_wrap, window, cx));
        }
        cx.notify();
    }

    fn staged_file_comments(&self, path: &str, cx: &App) -> Vec<ReviewComment> {
        self.state
            .read(cx)
            .review_comments(&self.chat_id)
            .iter()
            .filter(|comment| comment.is_file() && comment.path == path)
            .cloned()
            .collect()
    }

    fn trim_document_cache(&mut self, cx: &App) {
        let mut protected_paths = self
            .state
            .read(cx)
            .review_comments(&self.chat_id)
            .iter()
            .filter(|comment| comment.is_file())
            .map(|comment| comment.path.clone())
            .collect::<HashSet<_>>();
        if let Some(path) = self.editor_path.as_ref() {
            protected_paths.insert(path.clone());
        }
        for path in self.preview.trim_document_cache(&protected_paths) {
            self.definition_providers.remove(&path);
            tracing::debug!(path = %path, "evicted inactive workspace document");
        }
    }

    fn require_review_comment_flush(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some(document) = self.preview.documents.get_mut(path) else {
            return;
        };
        if !document.is_dirty() {
            return;
        }
        document.review_comment_flush_pending = true;
        let key = self.chat_id.clone();
        let source = self.review_comment_flush_source;
        self.state.update(cx, |state, cx| {
            state.begin_review_comment_flush(&key, source);
            cx.notify();
        });
    }

    fn finish_review_comment_flush_if_idle(&mut self, cx: &mut Context<Self>) {
        if self
            .preview
            .documents
            .values()
            .any(|document| document.review_comment_flush_pending)
        {
            return;
        }
        let key = self.chat_id.clone();
        let source = self.review_comment_flush_source;
        self.state.update(cx, |state, cx| {
            state.finish_review_comment_flush(&key, source);
            cx.notify();
        });
    }

    pub(super) fn cancel_review_comment_flush(&mut self, cx: &mut Context<Self>) {
        for document in self.preview.documents.values_mut() {
            document.review_comment_flush_pending = false;
        }
        self.finish_review_comment_flush_if_idle(cx);
    }

    fn sync_editor_comment_anchors(
        &mut self,
        path: &str,
        editor: &Entity<super::editor::FileEditorState>,
        cx: &mut Context<Self>,
    ) {
        let comments = self.staged_file_comments(path, cx);
        let anchors = self
            .preview
            .comment_anchors
            .entry(path.to_string())
            .or_default();
        anchors.retain(|id, _| comments.iter().any(|comment| comment.id == *id));
        let missing = comments
            .into_iter()
            .filter(|comment| !anchors.contains_key(&comment.id))
            .collect::<Vec<_>>();
        for comment in missing {
            let anchor = editor.update(cx, |state, cx| {
                let line = comment.line.min(state.text().lines_len().max(1) as u32);
                let (range, edge) = comment_anchor_range(state.text(), line)?;
                let range = state.create_decorations_collection(
                    vec![TextDecoration::new(range, HighlightStyle::default())],
                    cx,
                );
                Some(EditorCommentAnchor { range, edge })
            });
            if let Some(anchor) = anchor {
                self.preview
                    .comment_anchors
                    .entry(path.to_string())
                    .or_default()
                    .insert(comment.id, anchor);
            }
        }
    }

    fn sync_editor_comment_lines(
        &mut self,
        path: &str,
        editor: &Entity<super::editor::FileEditorState>,
        cx: &mut Context<Self>,
    ) {
        let Some(anchors) = self.preview.comment_anchors.get(path) else {
            return;
        };
        let (updates, detached) = editor.read_with(cx, |state, cx| {
            let mut updates = Vec::new();
            let mut detached = Vec::new();
            for (id, anchor) in anchors {
                if let Some(range) = anchor.range.get_ranges(cx).into_iter().next() {
                    updates.push((
                        id.clone(),
                        tracked_comment_line(state.text(), &range, anchor.edge),
                    ));
                } else {
                    detached.push(id.clone());
                }
            }
            (updates, detached)
        });
        if !detached.is_empty() {
            if let Some(anchors) = self.preview.comment_anchors.get_mut(path) {
                anchors.retain(|id, _| !detached.contains(id));
            }
            self.sync_editor_comment_anchors(path, editor, cx);
        }
        if let Some(draft) = self.preview.comment_draft.as_mut()
            && draft.path == path
            && let Some((_, line)) = updates
                .iter()
                .find(|(id, _)| draft.editing_id.as_ref() == Some(id))
        {
            draft.line = *line;
        }
        if !updates.is_empty() {
            let key = self.chat_id.clone();
            self.state.update(cx, |state, cx| {
                for (id, line) in updates {
                    state.update_review_comment_line(&key, &id, line);
                }
                cx.notify();
            });
        }
    }

    fn open_editor_comment_draft(
        &mut self,
        path: String,
        line: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let placeholder = if self
            .preview
            .documents
            .get(&path)
            .is_some_and(|d| d.show_markdown)
        {
            "Request a change…"
        } else {
            "Add a comment…"
        };
        let input = cx.new(|cx| {
            ComposerInput::new(placeholder, cx)
                .with_text_metrics(12.0, crate::composer::INPUT_LINE_HEIGHT)
        });
        let events = cx.subscribe(&input, |this: &mut Self, _, event, cx| match event {
            ComposerInputEvent::Submitted => this.commit_editor_comment(cx),
            ComposerInputEvent::Edited => cx.notify(),
            _ => {}
        });
        let focus = input.read(cx).focus_handle(cx);
        self.preview.comment_draft = Some(EditorCommentDraft {
            editing_id: None,
            key: self.chat_id.clone(),
            path,
            line,
            input,
            _events: events,
        });
        self.preview.active_comment = None;
        window.focus(&focus, cx);
        cx.notify();
    }

    pub(super) fn edit_editor_comment(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(comment) = self
            .state
            .read(cx)
            .review_comments(&self.chat_id)
            .iter()
            .find(|comment| comment.id == id && comment.is_file())
            .cloned()
        else {
            return;
        };
        self.open_editor_comment_draft(comment.path, comment.line, window, cx);
        let draft = self.preview.comment_draft.as_mut().unwrap();
        draft.editing_id = Some(comment.id);
        draft
            .input
            .update(cx, |input, cx| input.set_text(comment.body, cx));
        cx.notify();
    }

    pub(super) fn cancel_editor_comment(&mut self, cx: &mut Context<Self>) {
        if let Some(draft) = self.preview.comment_draft.take() {
            self.preview.active_comment = draft.editing_id;
        }
        self.trim_document_cache(cx);
        cx.notify();
    }

    pub(super) fn commit_editor_comment(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.preview.comment_draft.take() else {
            return;
        };
        let body = draft.input.read(cx).text().trim().to_string();
        if body.is_empty() {
            self.preview.active_comment = draft.editing_id;
            cx.notify();
            return;
        }
        if let Some(id) = draft.editing_id {
            self.state.update(cx, |state, cx| {
                state.update_review_comment_body(&draft.key, &id, body);
                cx.notify();
            });
            self.preview.active_comment = Some(id);
            self.trim_document_cache(cx);
            cx.notify();
            return;
        }
        let comment = ReviewComment::file(draft.path.clone(), draft.line, body);
        self.state.update(cx, |state, cx| {
            state.add_review_comment(&draft.key, comment);
            cx.notify();
        });
        if let Some(editor) = self
            .preview
            .documents
            .get(&draft.path)
            .and_then(|document| document.editor.clone())
        {
            self.sync_editor_comment_anchors(&draft.path, &editor, cx);
        }
        self.preview.active_comment = None;
        self.require_review_comment_flush(&draft.path, cx);
        if self.preview.autosave_enabled
            && self
                .preview
                .documents
                .get(&draft.path)
                .is_some_and(FileDocument::can_autosave)
        {
            self.save_document(draft.path, cx);
        }
        cx.notify();
    }

    pub(super) fn remove_editor_comment(&mut self, id: &str, cx: &mut Context<Self>) {
        let key = self.chat_id.clone();
        let removed_path = self
            .state
            .read(cx)
            .review_comments(&key)
            .iter()
            .find(|comment| comment.id == id && comment.is_file())
            .map(|comment| comment.path.clone());
        self.state.update(cx, |state, cx| {
            state.remove_review_comment(&key, id);
            cx.notify();
        });
        for anchors in self.preview.comment_anchors.values_mut() {
            anchors.remove(id);
        }
        if self.preview.active_comment.as_deref() == Some(id) {
            self.preview.active_comment = None;
        }
        if let Some(path) = removed_path
            && self
                .state
                .read(cx)
                .review_comments(&key)
                .iter()
                .all(|comment| !comment.is_file() || comment.path != path)
            && let Some(document) = self.preview.documents.get_mut(&path)
        {
            document.review_comment_flush_pending = false;
        }
        self.finish_review_comment_flush_if_idle(cx);
        self.trim_document_cache(cx);
        cx.notify();
    }

    pub(super) fn open_markdown_comment(
        &mut self,
        path: String,
        line: u32,
        source: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self
            .preview
            .documents
            .get(&path)
            .and_then(|d| d.editor.as_ref())
        else {
            return;
        };
        if !editor.read(cx).context_menu_capabilities().is_editable()
            || editor.read(cx).value().as_ref() != source
        {
            return;
        }
        self.open_editor_comment_draft(path, line, window, cx);
    }

    fn toggle_editor_comment(&mut self, id: String, cx: &mut Context<Self>) {
        if self.preview.active_comment.as_deref() == Some(id.as_str()) {
            self.preview.active_comment = None;
        } else {
            self.preview.active_comment = Some(id);
            self.preview.comment_draft = None;
        }
        cx.notify();
    }

    pub(super) fn open_file(&mut self, path: String, cx: &mut Context<Self>) {
        if self.preview.active.as_deref() != Some(&path) {
            self.preview.outline_symbols.clear();
            self.preview.outline_path = None;
            self.preview.outline_task = None;
            self.preview.outline_list.reset(0);
            self.file_history = None;
            self.reset_code_find_document();
        }
        if self
            .preview
            .active
            .as_ref()
            .is_some_and(|active| active != &path)
        {
            self.suspend_images(cx);
            if let Some(view) = self
                .preview
                .active
                .as_ref()
                .and_then(|active| self.preview.documents.get(active))
                .and_then(|d| d.markdown.clone())
            {
                view.update(cx, |view, cx| view.suspend(cx));
            }
        }

        let leaving_reload_confirmation = self
            .preview
            .reload_confirmation
            .as_deref()
            .is_some_and(|pending| pending != path);
        if leaving_reload_confirmation {
            self.cancel_reload_confirmation(cx);
        }
        self.preview.active = Some(path.clone());
        self.preview.touch_document(&path);
        self.blame_on_open(&path, cx);
        if !self.preview.documents.contains_key(&path) {
            let Some(context) = self.request_context.as_ref() else {
                return;
            };
            self.preview.documents.insert(
                path.clone(),
                FileDocument::loading(document_key(context, path.clone())),
            );
            self.read_file(path, cx);
        } else if self.preview.documents.get(&path).is_some_and(|d| {
            d.image.is_none()
                && (super::image_preview::is_image(&path)
                    || (d.file.is_none() && d.read_task.is_none()))
        }) {
            self.read_file(path, cx);
        } else {
            self.sync_preview_list();
        }
        self.trim_document_cache(cx);
        if self.preview.outline_open { self.request_file_outline(cx); }
        if self.code_find.is_some() { self.update_code_find(cx); }
        cx.notify();
    }

    fn read_file(&mut self, path: String, cx: &mut Context<Self>) {
        if super::image_preview::is_image(&path) {
            self.read_image_file(path, cx);
            return;
        }
        let Some(context) = self.request_context.clone() else {
            return;
        };
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            if let Some(document) = self.preview.documents.get_mut(&path) {
                document.phase =
                    DocumentPhase::Error("Workspace service is still starting.".into());
            }
            return;
        };
        let Some(document) = self.preview.documents.get_mut(&path) else {
            return;
        };
        let key = document_key(&context, path.clone());
        document.key = key.clone();
        let generation = document.begin_load();
        let request = ReadWorkspaceFileRequest {
            target: context.target.clone(),
            path: path.clone(),
        };
        let client = WorkspaceFilesClient::new(engine, context.clone());
        let task_path = path.clone();
        let task_key = key.clone();
        let task = cx.spawn(async move |this, cx| {
            let mut result = client.read_file(request.clone()).await;
            if result.as_ref().is_err_and(|error| error.retryable()) {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(250))
                    .await;
                result = client.read_file(request).await;
            }
            let _ = this.update(cx, |surface, cx| {
                if surface.request_context.as_ref() != Some(&context) {
                    return;
                }
                let Some(document) = surface.preview.documents.get_mut(&task_path) else {
                    return;
                };
                if !document.accepts(&task_key, generation) {
                    return;
                }
                document.read_task = None;
                match result {
                    Ok(file) => {
                        let highlight = file
                            .text
                            .as_ref()
                            .zip(file.content_hash.as_ref())
                            .map(|(source, hash)| (source.clone(), hash.clone()));
                        document.set_loaded(file);
                        surface.sync_preview_list();
                        if let Some((source, hash)) = highlight {
                            surface.request_file_highlight(task_path.clone(), source, hash, cx);
                        }
                        if surface.preview.outline_open && surface.preview.active.as_deref() == Some(&task_path) { surface.request_file_outline(cx); }
                        if surface.code_find.is_some() && surface.preview.active.as_deref() == Some(&task_path) { surface.update_code_find(cx); }
                    }
                    Err(error) => {
                        tracing::warn!(path = %task_path, error = %error, "workspace file load failed");
                        document.set_error(error.to_string());
                        surface.sync_preview_list();
                    }
                }
                surface.trim_document_cache(cx);
                cx.notify();
            });
        });
        if let Some(document) = self.preview.documents.get_mut(&path)
            && document.accepts(&key, generation)
        {
            document.read_task = Some(task);
        }
        self.sync_preview_list();
        cx.notify();
    }

    fn read_image_file(&mut self, path: String, cx: &mut Context<Self>) {
        // A rename can give an edited text buffer an image extension. Never
        // discard that buffer (or an in-flight save) to create a preview.
        if self.preview.documents.get(&path).is_some_and(|d| {
            d.is_dirty() || d.pending_save.is_some() || matches!(d.phase, DocumentPhase::Saving)
        }) {
            return;
        }
        let Some(context) = self.request_context.clone() else {
            return;
        };
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            if let Some(document) = self.preview.documents.get_mut(&path) {
                document.set_error("Workspace service is still starting.");
            }
            return;
        };
        let client = WorkspaceFilesClient::new(engine, context.clone());
        let view =
            cx.new(|cx| super::image_preview::ImagePreview::new(path.clone(), context, client, cx));
        if !self.preview.images_visible {
            view.update(cx, |view, cx| view.suspend(cx));
        }
        if let Some(document) = self.preview.documents.get_mut(&path) {
            document.begin_load();
            document.image = Some(view);
            document.file = None;
            document.editor = None;
            document.editor_events = None;
            document.editor_observer = None;
            document.lines = Arc::new(Vec::new());
            document.phase = DocumentPhase::ReadOnly(WorkspaceReadOnlyReason::Binary);
        }
        cx.notify();
    }

    fn request_file_highlight(
        &mut self,
        path: String,
        source: String,
        content_hash: String,
        cx: &mut Context<Self>,
    ) {
        let Some(language) = mast_syntax::language_for_path(&path) else {
            return;
        };
        let Some((document_key, generation, revision)) = self
            .preview
            .documents
            .get(&path)
            .map(|document| (document.key.clone(), document.generation, document.revision))
        else {
            return;
        };
        let key = DocumentHighlightKey::new(language, &source);
        if let Some(document) = self.preview.syntax_cache.get(&key) {
            if let Some(editor) = self
                .preview
                .documents
                .get(&path)
                .and_then(|file| file.editor.clone())
            {
                super::editor_adapter::install_highlighter(&editor, source, document.clone(), cx);
            }
            self.preview.highlights.insert(
                path,
                HighlightedFile {
                    content_hash,
                    document,
                },
            );
            cx.notify();
            return;
        }
        let highlight_path = path.clone();
        let task_document_key = document_key.clone();
        let source_for_install = source.clone();
        let task = cx.spawn(async move |this, cx| {
            let request_path = highlight_path.clone();
            let highlighted = cx
                .background_executor()
                .spawn(async move {
                    mast_syntax::highlight(mast_syntax::HighlightRequest {
                        source: &source,
                        path: Some(&request_path),
                        fence_tag: None,
                    })
                    .ok()
                    .map(Arc::new)
                })
                .await;
            let _ = this.update(cx, |surface, cx| {
                let still_current = surface
                    .preview
                    .documents
                    .get_mut(&highlight_path)
                    .is_some_and(|document| {
                        let current = file_highlight_result_is_current(
                            document,
                            &task_document_key,
                            generation,
                            revision,
                            &content_hash,
                        );
                        if current {
                            document.highlight_task = None;
                        }
                        current
                    });
                if !still_current {
                    return;
                }
                if let Some(document) = highlighted {
                    surface.preview.syntax_cache.insert(key, document.clone());
                    if let Some(editor) = surface
                        .preview
                        .documents
                        .get(&highlight_path)
                        .and_then(|file| file.editor.clone())
                    {
                        super::editor_adapter::install_highlighter(
                            &editor,
                            source_for_install,
                            document.clone(),
                            cx,
                        );
                    }
                    surface.preview.highlights.insert(
                        highlight_path.clone(),
                        HighlightedFile {
                            content_hash,
                            document,
                        },
                    );
                    cx.notify();
                }
                surface.trim_document_cache(cx);
            });
        });
        if let Some(document) = self.preview.documents.get_mut(&path)
            && document.accepts(&document_key, generation)
        {
            document.highlight_task = Some(task);
        }
    }

    pub(super) fn on_editor_change(&mut self, path: &str, cx: &mut Context<Self>) {
        let provider = self.definition_providers.get(path).cloned();
        if let Some(provider) = &provider { provider.invalidate_source(); }
        let Some(editor) = self
            .preview
            .documents
            .get(path)
            .and_then(|document| document.editor.clone())
        else {
            return;
        };
        if provider.is_some() {
            let editor = editor.downgrade();
            cx.spawn(async move |_, cx| { let _ = editor.update(cx, |editor, cx| editor.clear_hover_state(cx)); }).detach();
        }
        let source = editor.read(cx).value();
        let revision = {
            let Some(document) = self.preview.documents.get_mut(path) else {
                return;
            };
            document.mark_user_edit();
            document.revision
        };
        self.sync_editor_comment_lines(path, &editor, cx);
        if !self.staged_file_comments(path, cx).is_empty() {
            self.require_review_comment_flush(path, cx);
        }
        self.request_editor_highlight(path.to_string(), source.to_string(), revision, cx);
        if self.preview.outline_open && self.preview.active.as_deref() == Some(path) { self.request_file_outline_with_source(Some(source.clone()), cx); }
        if self.code_find.is_some() && self.preview.active.as_deref() == Some(path) { self.update_code_find_with_source(Some(source), cx); }
        self.schedule_autosave(path.to_string(), cx);
        cx.emit(FilesEvent::TitleChanged);
        cx.notify();
    }

    fn request_file_outline(&mut self, cx: &mut Context<Self>) {
        self.request_file_outline_with_source(None, cx);
    }

    fn request_file_outline_with_source(&mut self, supplied: Option<SharedString>, cx: &mut Context<Self>) {
        let Some(path) = self.preview.active.clone() else { return; };
        let Some(document) = self.preview.documents.get(&path) else { return; };
        let source = supplied.or_else(|| document.editor.as_ref().map(|editor| editor.read(cx).value()))
            .or_else(|| document.file.as_ref().and_then(|file| file.text.as_ref().map(|text| SharedString::from(text.clone()))));
        let Some(source) = source else { return; };
        let key = document.key.clone();
        let generation = document.generation;
        let revision = document.revision;
        let content_hash = document.loaded_hash.clone();
        self.preview.outline_path = Some(path.clone());
        self.preview.outline_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(120)).await;
            let task_path = path.clone();
            let symbols = cx.background_executor().spawn(async move { mast_syntax::symbols::extract(&source, &task_path, 5_000) }).await;
            let _ = this.update(cx, |this, cx| {
                if !this.preview.outline_open || this.preview.active.as_deref() != Some(&path) || !this.preview.documents.get(&path).is_some_and(|document| document.accepts(&key, generation) && document.revision == revision && document.loaded_hash == content_hash) { return; }
                this.preview.outline_symbols = symbols;
                this.preview.outline_list.reset_with_uniform_height(this.preview.outline_symbols.len(), px(28.0));
                this.preview.outline_task = None;
                cx.notify();
            });
        }));
    }

    fn render_outline_row(&mut self, index: usize, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(symbol) = self.preview.outline_symbols.get(index) else { return gpui::Empty.into_any_element(); };
        let line = symbol.start_line;
        let label = format!("{}  {} · {}", format!("{:?}", symbol.kind).to_lowercase(), symbol.name, line);
        let theme = Theme::of(cx).clone();
        div().id(("file-outline-symbol", index)).h(px(28.0)).px(px(10.0)).w_full().flex().items_center().cursor_pointer().text_color(theme.text).hover(|style| style.bg(theme.surface_raised)).child(div().truncate().child(label))
            .on_click(cx.listener(move |this, _, window, cx| { this.record_code_jump(line, cx); this.reveal_editor_location(line, None, cx); this.focus_editor(window, cx); }))
            .into_any_element()
    }

    fn request_editor_highlight(
        &mut self,
        path: String,
        source: String,
        revision: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(language) = mast_syntax::language_for_path(&path) else {
            return;
        };
        let Some((document_key, generation)) = self
            .preview
            .documents
            .get(&path)
            .map(|document| (document.key.clone(), document.generation))
        else {
            return;
        };
        let cache_key = DocumentHighlightKey::new(language, &source);
        let task_path = path.clone();
        let task_document_key = document_key.clone();
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            let request_path = task_path.clone();
            let source_for_parse = source.clone();
            let highlighted = cx
                .background_executor()
                .spawn(async move {
                    mast_syntax::highlight(mast_syntax::HighlightRequest {
                        source: &source_for_parse,
                        path: Some(&request_path),
                        fence_tag: None,
                    })
                    .ok()
                    .map(Arc::new)
                })
                .await;
            let _ = this.update(cx, |surface, cx| {
                let Some(document) = surface.preview.documents.get_mut(&task_path) else {
                    return;
                };
                if !document.accepts(&task_document_key, generation)
                    || document.revision != revision
                {
                    return;
                }
                document.highlight_task = None;
                let Some(highlighted) = highlighted else {
                    surface.trim_document_cache(cx);
                    return;
                };
                let editor = document.editor.clone();
                surface
                    .preview
                    .syntax_cache
                    .insert(cache_key, highlighted.clone());
                if let Some(editor) = editor {
                    super::editor_adapter::install_highlighter(&editor, source, highlighted, cx);
                }
                surface.trim_document_cache(cx);
                cx.notify();
            });
        });
        if let Some(document) = self.preview.documents.get_mut(&path)
            && document.accepts(&document_key, generation)
        {
            document.highlight_task = Some(task);
        }
    }

    pub(super) fn schedule_autosave(&mut self, path: String, cx: &mut Context<Self>) {
        if !self.preview.autosave_enabled || self.preview.autosave_paused_for_reload(&path) {
            return;
        }
        let delay = Duration::from_millis(self.preview.autosave_delay_ms);
        let Some((key, generation, revision)) = self
            .preview
            .documents
            .get(&path)
            .filter(|document| document.can_autosave())
            .map(|document| (document.key.clone(), document.generation, document.revision))
        else {
            return;
        };
        let task_path = path.clone();
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |surface, cx| {
                let still_current = surface.preview.autosave_enabled
                    && !surface.preview.autosave_paused_for_reload(&task_path)
                    && surface
                        .preview
                        .documents
                        .get(&task_path)
                        .is_some_and(|document| {
                            document.accepts(&key, generation)
                                && document.revision == revision
                                && document.can_autosave()
                        });
                if still_current {
                    surface.save_document(task_path, cx);
                }
            });
        });
        if let Some(document) = self.preview.documents.get_mut(&path) {
            document.autosave_task = Some(task);
        }
    }

    pub(super) fn save_document(&mut self, path: String, cx: &mut Context<Self>) {
        if self.target_change_pending {
            return;
        }
        let Some(context) = self.request_context.clone() else {
            return;
        };
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            if let Some(document) = self.preview.documents.get_mut(&path) {
                document.autosave_task = None;
                document.phase =
                    DocumentPhase::SaveFailed("Workspace service is unavailable.".into());
            }
            cx.notify();
            return;
        };
        let Some(editor) = self
            .preview
            .documents
            .get(&path)
            .and_then(|document| document.editor.clone())
        else {
            return;
        };
        let text = editor.read(cx).value().to_string();
        let Some((key, generation, pending)) =
            self.preview.documents.get_mut(&path).and_then(|document| {
                let key = document.key.clone();
                let generation = document.generation;
                document
                    .begin_save(text)
                    .map(|pending| (key, generation, pending))
            })
        else {
            return;
        };
        let request = WriteWorkspaceFileRequest {
            expected_checkout_id: pending.expected_checkout_id.clone(),
            target: context.target.clone(),
            path: path.clone(),
            text: pending.text.clone(),
            expected_content_hash: pending.expected_content_hash.clone(),
            encoding: pending.encoding,
            line_ending: pending.line_ending,
        };
        let revision = pending.revision;
        let task_path = path.clone();
        let task_key = key.clone();
        let client = WorkspaceFilesClient::new(engine, context.clone());
        let task = cx.spawn(async move |this, cx| {
            let result = client.write_file(request).await;
            let _ = this.update(cx, |surface, cx| {
                if surface.request_context.as_ref() != Some(&context) {
                    return;
                }
                let Some(document) = surface.preview.documents.get_mut(&task_path) else {
                    return;
                };
                if !document.accepts(&task_key, generation) {
                    return;
                }
                match result {
                    Ok(WriteWorkspaceFileOutcome::Written { file }) => {
                        let hash = file.content_hash.clone();
                        if document.finish_save(revision, hash.clone())
                            && let Some(loaded) = document.file.as_mut()
                        {
                            loaded.content_hash = Some(hash);
                            loaded.size = file.size;
                            loaded.modified_at = file.modified_at;
                        }
                    }
                    Ok(WriteWorkspaceFileOutcome::Conflict {
                        current_content_hash,
                        ..
                    }) => {
                        tracing::warn!(path = %task_path, "workspace file save conflicted");
                        document.conflict_save(revision, current_content_hash);
                    }
                    Err(error) => {
                        tracing::warn!(path = %task_path, error = %error, "workspace file save failed");
                        document.fail_save(revision, error.to_string());
                    }
                }
                let save_again = document.can_autosave();
                let reconcile = document.reconcile_after_save;
                document.reconcile_after_save = false;
                if document.review_comment_flush_pending
                    && document_finishes_review_comment_flush(document)
                {
                    document.review_comment_flush_pending = false;
                }
                if save_again {
                    if surface.preview.close_requested || surface.target_change_pending {
                        surface.save_document(task_path.clone(), cx);
                    } else {
                        surface.schedule_autosave(task_path.clone(), cx);
                    }
                }
                if reconcile {
                    surface.reconcile_document(task_path.clone(), cx);
                }
                surface.finish_review_comment_flush_if_idle(cx);
                surface.finish_pending_lifecycle(cx);
                surface.trim_document_cache(cx);
                cx.emit(FilesEvent::TitleChanged);
                cx.notify();
            });
        });
        if let Some(document) = self.preview.documents.get_mut(&path)
            && document.accepts(&key, generation)
        {
            document.save_task = Some(task);
        }
        cx.notify();
    }

    pub fn has_unsaved_changes(&self) -> bool {
        self.preview.has_unsaved_changes()
    }

    pub fn prepare_close(&mut self, cx: &mut Context<Self>) -> FilesCloseDisposition {
        let dirty_paths = self.preview.dirty_paths();
        if dirty_paths.is_empty() {
            self.suspend_images(cx);
            return FilesCloseDisposition::Allow;
        }
        self.preview.close_requested = true;
        let blocked = dirty_paths.iter().any(|path| {
            self.preview
                .documents
                .get(path)
                .is_some_and(document_blocks_lifecycle)
        });
        for path in dirty_paths {
            if self
                .preview
                .documents
                .get(&path)
                .is_some_and(FileDocument::can_autosave)
            {
                self.save_document(path, cx);
            }
        }
        cx.notify();
        if blocked {
            FilesCloseDisposition::Blocked
        } else {
            FilesCloseDisposition::Pending
        }
    }

    fn retry_pending_close(&mut self, cx: &mut Context<Self>) {
        let paths = self.preview.dirty_paths();
        for path in paths {
            if self
                .preview
                .documents
                .get(&path)
                .is_some_and(FileDocument::can_save)
            {
                self.save_document(path, cx);
            }
        }
    }

    fn keep_open(&mut self, cx: &mut Context<Self>) {
        self.preview.close_requested = false;
        cx.emit(FilesEvent::CloseCancelled);
        cx.notify();
    }

    fn discard_changes_and_close(&mut self, cx: &mut Context<Self>) {
        let closing = self.preview.close_requested;
        for document in self.preview.documents.values_mut() {
            document.discard_changes();
        }
        self.cancel_review_comment_flush(cx);
        self.preview.close_requested = false;
        if closing {
            cx.emit(FilesEvent::CloseReady);
        } else if self.target_change_pending {
            self.apply_pending_target(cx);
        } else {
            cx.emit(FilesEvent::CloseReady);
        }
        cx.emit(FilesEvent::TitleChanged);
        cx.notify();
    }

    fn finish_pending_lifecycle(&mut self, cx: &mut Context<Self>) {
        if self.preview.close_requested && !self.preview.has_unsaved_changes() {
            self.preview.close_requested = false;
            cx.emit(FilesEvent::CloseReady);
        }
        if self.target_change_pending && !self.preview.has_unsaved_changes() {
            self.apply_pending_target(cx);
        }
    }

    pub(super) fn reconcile_document(&mut self, path: String, cx: &mut Context<Self>) {
        if super::image_preview::is_image(&path)
            && !self.preview.documents.get(&path).is_some_and(|d| {
                d.is_dirty() || d.pending_save.is_some() || matches!(d.phase, DocumentPhase::Saving)
            })
        {
            if self.preview.documents.contains_key(&path) {
                if self.preview.images_visible && self.preview.active.as_deref() == Some(&path) {
                    self.read_image_file(path, cx);
                } else if let Some(view) = self
                    .preview
                    .documents
                    .get(&path)
                    .and_then(|d| d.image.clone())
                {
                    view.update(cx, |view, cx| view.suspend(cx));
                }
            }
            return;
        }
        let Some(context) = self.request_context.clone() else {
            return;
        };
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let Some(document) = self.preview.documents.get_mut(&path) else {
            return;
        };
        if matches!(document.phase, DocumentPhase::Saving) {
            document.reconcile_after_save = true;
            return;
        }
        let key = document.key.clone();
        let generation = document.generation;
        let request = ReadWorkspaceFileRequest {
            target: context.target.clone(),
            path: path.clone(),
        };
        let client = WorkspaceFilesClient::new(engine, context.clone());
        let task_path = path.clone();
        let task_key = key.clone();
        let task = cx.spawn(async move |this, cx| {
            let started_at = Instant::now();
            let result = client.read_file(request).await;
            tracing::trace!(
                path = %task_path,
                elapsed_ms = started_at.elapsed().as_millis(),
                success = result.is_ok(),
                error = ?result.as_ref().err(),
                "workspace document reconciliation read completed"
            );
            let _ = this.update(cx, |surface, cx| {
                if surface.request_context.as_ref() != Some(&context) {
                    return;
                }
                let Some(document) = surface.preview.documents.get_mut(&task_path) else {
                    return;
                };
                if !document.accepts(&task_key, generation) {
                    return;
                }
                if matches!(document.phase, DocumentPhase::Saving) {
                    document.reconcile_after_save = true;
                    return;
                }
                document.reconcile_task = None;
                let Ok(file) = result else {
                    return;
                };
                if file.content_hash == document.saved_hash {
                    let recovered = if matches!(document.phase, DocumentPhase::DeletedOnDisk) {
                        document.restore_on_disk(file);
                        true
                    } else if matches!(document.phase, DocumentPhase::ExternallyModified { .. }) {
                        document.phase = DocumentPhase::Ready;
                        true
                    } else {
                        false
                    };
                    if document.can_autosave() {
                        surface.schedule_autosave(task_path.clone(), cx);
                    }
                    if recovered {
                        cx.notify();
                    }
                    return;
                }
                if document.is_dirty() {
                    document.mark_external(file.content_hash);
                } else {
                    document.queue_external_reload(file);
                }
                cx.notify();
            });
        });
        if let Some(document) = self.preview.documents.get_mut(&path)
            && document.accepts(&key, generation)
        {
            document.reconcile_task = Some(task);
        }
    }

    pub(super) fn reconcile_open_documents(&mut self, cx: &mut Context<Self>) {
        let paths = self.preview.documents.keys().cloned().collect::<Vec<_>>();
        for path in paths {
            self.reconcile_document(path, cx);
        }
    }

    pub(super) fn reconcile_created_documents(&mut self, path: &str, cx: &mut Context<Self>) {
        let paths = self
            .preview
            .documents
            .keys()
            .filter(|document_path| path_is_same_or_descendant(document_path, path))
            .cloned()
            .collect::<Vec<_>>();
        for path in paths {
            self.reconcile_document(path, cx);
        }
    }

    pub(super) fn invalidate_markdown_images(
        &mut self,
        path: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        for document in self.preview.documents.values() {
            if let Some(view) = &document.markdown {
                view.update(cx, |view, cx| view.invalidate_images(path, cx));
            }
        }
    }

    pub(super) fn mark_document_deleted(&mut self, path: &str, cx: &mut Context<Self>) {
        let mut changed = false;
        for (document_path, document) in &mut self.preview.documents {
            if path_is_same_or_descendant(document_path, path) {
                document.mark_deleted();
                if let Some(view) = &document.image {
                    view.update(cx, |view, cx| view.deleted(cx));
                }
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    }

    pub(super) fn rename_documents(
        &mut self,
        old_path: &str,
        new_path: String,
        cx: &mut Context<Self>,
    ) -> Vec<(String, String)> {
        let renames = self
            .preview
            .documents
            .keys()
            .filter_map(|path| {
                renamed_document_path(path, old_path, &new_path)
                    .map(|renamed| (path.clone(), renamed))
            })
            .collect::<Vec<_>>();
        let image_renames: HashSet<_> = renames
            .iter()
            .filter(|(old, new)| {
                super::image_preview::is_image(old) || super::image_preview::is_image(new)
            })
            .map(|(_, new)| new.clone())
            .collect();
        for (old_document_path, new_document_path) in &renames {
            if let Some(provider) = self.definition_providers.remove(old_document_path) {
                provider.set_path(new_document_path.clone());
                self.definition_providers.insert(new_document_path.clone(), provider);
            }
            let Some(mut document) = self.preview.documents.remove(old_document_path) else {
                continue;
            };
            if let Some(view) = document.image.take() {
                view.update(cx, |view, cx| view.suspend(cx));
            }
            document.generation = document.generation.wrapping_add(1);
            let needs_review =
                document.is_dirty() || matches!(document.phase, DocumentPhase::Saving);
            document.read_task = None;
            document.highlight_task = None;
            document.autosave_task = None;
            document.save_task = None;
            document.reconcile_task = None;
            document.pending_save = None;
            document.key.path = new_document_path.clone();
            if let Some(file) = document.file.as_mut() {
                file.path = new_document_path.clone();
            }
            if let Some(editor) = document.editor.clone() {
                let event_path = new_document_path.clone();
                document.editor_events =
                    Some(super::editor::subscribe_to_changes(&editor, event_path, cx));
            }
            if needs_review {
                document.mark_external(None);
            }
            if self.preview.active.as_deref() == Some(old_document_path) {
                self.preview.active = Some(new_document_path.clone());
            }
            if self.editor_path.as_deref() == Some(old_document_path) {
                self.editor_path = Some(new_document_path.clone());
            }
            if let Some(highlight) = self.preview.highlights.remove(old_document_path) {
                self.preview
                    .highlights
                    .insert(new_document_path.clone(), highlight);
            }
            if let Some(anchors) = self.preview.comment_anchors.remove(old_document_path) {
                self.preview
                    .comment_anchors
                    .insert(new_document_path.clone(), anchors);
            }
            if let Some(draft) = self.preview.comment_draft.as_mut()
                && draft.path == *old_document_path
            {
                draft.path = new_document_path.clone();
            }
            self.preview.document_recency.retain(|recent_path| {
                recent_path != old_document_path && recent_path != new_document_path
            });
            self.preview
                .document_recency
                .push_back(new_document_path.clone());
            let key = self.chat_id.clone();
            self.state.update(cx, |state, _| {
                state.rename_review_comment_path(&key, old_document_path, new_document_path);
            });
            self.preview
                .documents
                .insert(new_document_path.clone(), document);
        }
        for (_, path) in &renames {
            if image_renames.contains(path)
                && self.preview.active.as_deref() == Some(path)
                && !self
                    .preview
                    .documents
                    .get(path)
                    .is_some_and(FileDocument::is_dirty)
            {
                self.read_file(path.clone(), cx);
            }
        }
        if !renames.is_empty() {
            self.file_history = None;
            if self.preview.outline_open { self.request_file_outline(cx); }
            if self.code_find.is_some() { self.reset_code_find_document(); self.update_code_find(cx); }
            cx.notify();
        }
        renames
    }

    fn apply_pending_external_reload(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(file) = self
            .preview
            .documents
            .get_mut(path)
            .and_then(|document| document.pending_external_reload.take())
        else {
            return;
        };
        let text = file.text.clone();
        let hash = file.content_hash.clone();
        let editor = self
            .preview
            .documents
            .get(path)
            .and_then(|document| document.editor.clone());
        if let (Some(editor), Some(text)) = (editor, text.clone()) {
            super::editor::replace_file_contents(&editor, text, window, cx);
        }
        if let Some(document) = self.preview.documents.get_mut(path) {
            document.apply_external_reload(file);
        }
        self.sync_preview_list();
        if let (Some(text), Some(hash)) = (text, hash) {
            self.request_file_highlight(path.to_string(), text, hash, cx);
        }
    }

    fn sync_preview_list(&self) {
        let count = self
            .preview
            .active
            .as_deref()
            .and_then(|path| self.preview.documents.get(path))
            .map(|document| document.lines.len())
            .unwrap_or(0);
        self.preview
            .list
            .reset_with_uniform_height(count, self.preview.line_height());
    }

    fn request_reload_active_document(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.preview.active.clone() else {
            return;
        };
        match self.preview.request_reload(&path) {
            ReloadDecision::ReloadNow => self.read_file(path, cx),
            ReloadDecision::AwaitDiscardConfirmation => cx.notify(),
        }
    }

    fn confirm_reload_active_document(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.preview.active.clone() else {
            return;
        };
        if self.preview.reload_confirmation.as_deref() != Some(path.as_str()) {
            return;
        }
        self.preview.reload_confirmation = None;
        self.read_file(path, cx);
    }

    fn cancel_reload_confirmation(&mut self, cx: &mut Context<Self>) {
        let pending = self.preview.reload_confirmation.take();
        if let Some(path) = pending
            && self
                .preview
                .documents
                .get(&path)
                .is_some_and(FileDocument::can_autosave)
        {
            self.schedule_autosave(path, cx);
        }
        cx.notify();
    }

    fn keep_external_edits(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.preview.active.clone() else {
            return;
        };
        if let Some(document) = self.preview.documents.get_mut(&path)
            && let DocumentPhase::ExternallyModified { disk_hash } = &document.phase
        {
            document.phase = DocumentPhase::Conflict {
                disk_hash: disk_hash.clone(),
            };
        }
        self.preview.reload_confirmation = None;
        cx.notify();
    }

    pub fn save_active_document(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.preview.active.clone() {
            self.save_document(path, cx);
        }
    }

    pub(super) fn render_preview(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::of(cx).clone();
        if let Some(reference) = self.pinned_reference.as_ref() {
            return super::code_ref_bar::pinned_view(reference, self.pinned_moved_to, &self.pinned_source, self.pinned_highlight.as_deref(), self.pinned_diff.as_ref(), &theme, self.preview.editor_text_size(), cx);
        }
        let typography_generation = crate::typography::generation(cx);
        if self.preview.typography_generation != typography_generation {
            self.preview.typography_generation = typography_generation;
            // Row heights are cached per item, including virtualized rows off
            // screen, so a code-size change leaves stale geometry behind.
            // `remeasure` re-derives them while holding the scroll position.
            self.preview.list.remeasure();
        }
        let Some(active) = self.preview.active.clone() else {
            return gpui::Empty.into_any_element();
        };
        let external = self.preview.documents.get(&active).is_some_and(|document| {
            matches!(
                document.phase,
                DocumentPhase::ExternallyModified { .. } | DocumentPhase::Conflict { .. }
            )
        });
        let confirming_reload = self.preview.reload_confirmation.as_deref() == Some(&active);
        let lifecycle_pending = self.preview.close_requested || self.target_change_pending;
        let lifecycle_blocked = lifecycle_pending
            && self
                .preview
                .documents
                .values()
                .any(document_blocks_lifecycle);
        let body = self.render_document_body(&active, &theme, window, cx);
        let outline = self.preview.outline_open.then(|| {
            let contents = if self.preview.outline_symbols.is_empty() {
                div().px(px(10.0)).py(px(6.0)).text_color(theme.text_muted).child(if self.preview.outline_task.is_some() { "Loading symbols…" } else { "No symbols in this file" }).into_any_element()
            } else {
                list(self.preview.outline_list.clone(), cx.processor(Self::render_outline_row))
                    .h(px((self.preview.outline_symbols.len() as f32 * 28.0).min(180.0)))
                    .with_sizing_behavior(ListSizingBehavior::Auto).into_any_element()
            };
            div().flex_none().flex().flex_col().border_b_1().border_color(theme.border)
                .child(div().px(px(10.0)).py(px(4.0)).text_color(theme.text_muted).child("Symbols"))
                .child(contents).into_any_element()
        });
        let history = self.render_file_history(cx);
        div()
            .size_full()
            .min_w_0()
            .flex()
            .flex_col()
            .when(lifecycle_pending, |element| {
                element.child(
                    div()
                        .min_h(px(32.0))
                        .py(px(6.0))
                        .flex_none()
                        .px(px(10.0))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .border_b_1()
                        .border_color(theme.warning.opacity(0.25))
                        .bg(theme.warning.opacity(0.055))
                        .text_size(px(11.0))
                        .text_color(theme.warning_muted)
                        .child(div().min_w_0().max_w_full().whitespace_normal().child(
                            if self.target_change_pending {
                                "Workspace changed. Switch back to save, or discard these edits."
                            } else if lifecycle_blocked {
                                "Changes could not be saved safely."
                            } else {
                                "Saving changes before closing…"
                            },
                        ))
                        .when(lifecycle_blocked || self.target_change_pending, |banner| {
                            banner
                                .child(
                                    div()
                                        .id("files-retry-close-save")
                                        .when(self.target_change_pending, |button| button.hidden())
                                        .ml_auto()
                                        .cursor_pointer()
                                        .when(true, |el| crate::components::review_text_action(el, &theme))
                                        .text_color(theme.text)
                                        .child("Retry")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.retry_pending_close(cx)
                                        })),
                                )
                                .when(!self.target_change_pending, |banner| {
                                    banner.child(
                                        div()
                                            .id("files-keep-open")
                                            .cursor_pointer()
                                            .when(true, |el| crate::components::review_text_action(el, &theme))
                                            .text_color(theme.text_muted)
                                            .child("Keep Open")
                                            .on_click(
                                                cx.listener(|this, _, _, cx| this.keep_open(cx)),
                                            ),
                                    )
                                })
                                .child(
                                    div()
                                        .id("files-discard-close-changes")
                                        .cursor_pointer()
                                        .when(true, |el| crate::components::review_text_action(el, &theme))
                                        .text_color(theme.danger_muted)
                                        .child("Discard Changes")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.discard_changes_and_close(cx)
                                        })),
                                )
                        }),
                )
            })
            .when(
                (external || confirming_reload) && !lifecycle_pending,
                |element| {
                    element.child(
                        div()
                            .min_h(px(32.0))
                            .py(px(6.0))
                            .flex_none()
                            .px(px(10.0))
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.0))
                            .border_b_1()
                            .border_color(theme.warning.opacity(0.25))
                            .bg(theme.warning.opacity(0.055))
                            .text_size(px(11.0))
                            .text_color(theme.warning_muted)
                            .child(div().min_w_0().max_w_full().whitespace_normal().child(
                                if confirming_reload {
                                    "Discard unsaved changes?"
                                } else {
                                    "This file changed outside Mast."
                                },
                            ))
                            .child(
                                div()
                                    .ml_auto()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(8.0))
                                    .when(!confirming_reload, |actions| {
                                        actions
                                            .child(
                                                div()
                                                    .id("files-keep-external-edits")
                                                    .cursor_pointer()
                                                    .when(true, |el| crate::components::review_text_action(el, &theme))
                                                    .text_color(theme.text_muted)
                                                    .child("Keep Editing")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.keep_external_edits(cx)
                                                    })),
                                            )
                                            .child(
                                                div()
                                                    .id("files-reload-external")
                                                    .cursor_pointer()
                                                    .when(true, |el| crate::components::review_text_action(el, &theme))
                                                    .text_color(theme.text)
                                                    .child("Reload from Disk")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.request_reload_active_document(cx)
                                                    })),
                                            )
                                    })
                                    .when(confirming_reload, |actions| {
                                        actions
                                            .child(
                                                div()
                                                    .id("files-cancel-reload")
                                                    .cursor_pointer()
                                                    .when(true, |el| crate::components::review_text_action(el, &theme))
                                                    .text_color(theme.text_muted)
                                                    .child("Cancel")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.cancel_reload_confirmation(cx)
                                                    })),
                                            )
                                            .child(
                                                div()
                                                    .id("files-confirm-reload")
                                                    .cursor_pointer()
                                                    .when(true, |el| crate::components::review_text_action(el, &theme))
                                                    .text_color(theme.text)
                                                    .child("Discard & Reload")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.confirm_reload_active_document(cx)
                                                    })),
                                            )
                                    }),
                            ),
                    )
                },
            )
            .children(outline)
            .children(history)
            .child(body)
            .into_any_element()
    }

    pub(super) fn render_editor_header(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let path = self.preview.active.clone()?;
        Some(self.render_breadcrumb(&path, theme, cx))
    }

    fn render_breadcrumb(
        &mut self,
        path: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let markdown = super::markdown_preview::is_markdown(path);
        let showing_markdown = self
            .preview
            .documents
            .get(path)
            .is_some_and(|d| d.show_markdown);
        let parts = path.split('/').collect::<Vec<_>>();
        let reveal_path = path.to_string();
        let tooltip_path: SharedString = path.to_string().into();
        let can_save = !self.target_change_pending
            && self
                .preview
                .documents
                .get(path)
                .is_some_and(FileDocument::can_save);
        let save_status =
            self.preview
                .documents
                .get(path)
                .and_then(|document| match &document.phase {
                    DocumentPhase::SaveFailed(error) => Some((
                        "Save failed",
                        theme.danger_muted,
                        can_save,
                        Some(error.clone()),
                    )),
                    DocumentPhase::Conflict { .. } => Some((
                        "Save conflict",
                        theme.warning_muted,
                        false,
                        Some(SharedString::from(
                            "The file changed on disk. Your editor buffer was preserved.",
                        )),
                    )),
                    DocumentPhase::DeletedOnDisk => Some((
                        "Deleted on disk",
                        theme.warning_muted,
                        false,
                        Some(SharedString::from(
                            "The file was removed on disk. Your editor buffer was preserved.",
                        )),
                    )),
                    DocumentPhase::ExternallyModified { .. } => Some((
                        "Changed on disk",
                        theme.warning_muted,
                        false,
                        Some(SharedString::from(
                            "The file changed on disk. Review it before saving.",
                        )),
                    )),
                    _ => None,
                });
        let mut crumbs = div()
            .id("files-breadcrumb-path")
            .min_w_0()
            .flex_1()
            .flex()
            .items_center()
            .overflow_hidden();
        for (index, part) in parts.iter().enumerate() {
            if index > 0 {
                crumbs = crumbs.child(
                    div()
                        .mx(px(4.0))
                        .text_size(px(11.0))
                        .text_color(theme.text_faint.opacity(0.65))
                        .child("›"),
                );
            }
            crumbs = crumbs.child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_family(theme.font_sans.clone())
                    .text_size(px(11.0))
                    .text_color(if index + 1 == parts.len() {
                        theme.text_muted
                    } else {
                        theme.text_faint
                    })
                    .child((*part).to_string()),
            );
        }
        crumbs = crumbs
            .tooltip(move |_, cx| {
                cx.new(|_| FileEditorTooltip {
                    text: tooltip_path.clone(),
                })
                .into()
            })
            .tooltip_show_delay(Duration::from_millis(350));
        toolbar(theme)
            .pr(px(crate::surface_chrome::CONTROL_GAP))
            .child(
                crate::file_icons::icon(
                    crate::file_icons::FileIconIdentity::file(path),
                    theme.appearance,
                )
                .size(px(14.0))
                .flex_none(),
            )
            .child(crumbs)
            .child(toolbar_button("files-blame", if self.blame_gutter_enabled() { "Hide blame" } else { "Show blame" }, theme)
                .when(true, |element| crate::components::file_toolbar_selection(element, theme, self.blame_gutter_enabled()))
                .on_click(cx.listener(|this, _, _, cx| this.toggle_blame_gutter(cx)))
                .child(icon(icons::GIT_BRANCH).size(px(crate::surface_chrome::ICON_SIZE)).text_color(theme.text_muted)))
            .child(toolbar_button("files-history", "File history", theme)
                .when(true, |element| crate::components::file_toolbar_selection(element, theme, self.file_history.is_some()))
                .on_click(cx.listener(|this, _, _, cx| this.toggle_file_history(cx)))
                .child(icon(icons::CLOCK_CIRCLE).size(px(crate::surface_chrome::ICON_SIZE)).text_color(theme.text_muted)))
            .child(
                toolbar_button("files-outline", "File symbols", theme)
                    .when(true, |element| crate::components::file_toolbar_selection(element, theme, self.preview.outline_open))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.preview.outline_open = !this.preview.outline_open;
                        if this.preview.outline_open { this.request_file_outline(cx); }
                        else { this.preview.outline_task = None; }
                        cx.notify();
                    }))
                    .child(icon(icons::LIST).size(px(crate::surface_chrome::ICON_SIZE)).text_color(theme.text_muted)),
            )
            .when(markdown, |element| {
                element.child(
                    toolbar_button(
                        "files-toggle-markdown",
                        if showing_markdown {
                            "Show Markdown code"
                        } else {
                            "Preview Markdown"
                        },
                        theme,
                    )
                    .when(true, |el| crate::components::file_toolbar_selection(el, theme, showing_markdown))
                    .on_click(cx.listener(|this, _, window, cx| {
                        let Some(path) = this.preview.active.clone() else {
                            return;
                        };
                        if let Some(document) = this.preview.documents.get_mut(&path) {
                            document.show_markdown = !document.show_markdown;
                            if !document.show_markdown
                                && let Some(view) = &document.markdown
                            {
                                view.update(cx, |view, cx| view.suspend(cx));
                            }
                        }
                        if this
                            .preview
                            .documents
                            .get(&path)
                            .is_some_and(|d| !d.show_markdown)
                        {
                            this.focus_editor(window, cx);
                        }
                        cx.notify();
                    }))
                    .child(
                        icon(if showing_markdown {
                            icons::FILE_CODE
                        } else {
                            icons::EYE
                        })
                        .size(px(crate::surface_chrome::ICON_SIZE))
                        .text_color(theme.text_muted),
                    ),
                )
            })
            .when_some(save_status, |element, (label, color, retry, detail)| {
                element.child(
                    div()
                        .id("files-save-status")
                        .h(px(crate::surface_chrome::CONTROL_SIZE))
                        .px(px(6.0))
                        .when(true, |element| crate::components::file_save_status(element, theme))
                        .flex()
                        .items_center()
                        .flex_none()
                        .font_family(theme.font_sans.clone())
                        .text_size(px(11.0))
                        .text_color(color)
                        .when(retry, |element| {
                            element
                                .cursor_pointer()
                                .role(gpui::Role::Button)
                                .aria_label("Save file")
                                .hover(|style| style.bg(crate::theme::wash(0.14)))
                                .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
                                    window.prevent_default()
                                })
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.save_active_document(cx)),
                                )
                        })
                        .when_some(detail, |element, detail| {
                            element
                                .tooltip(move |_, cx| {
                                    cx.new(|_| FileEditorTooltip {
                                        text: detail.clone(),
                                    })
                                    .into()
                                })
                                .tooltip_show_delay(Duration::from_millis(350))
                        })
                        .child(label),
                )
            })
            .child(
                toolbar_button("files-reveal-active", "Reveal file in tree", theme)
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(FilesEvent::RevealFile(reveal_path.clone()));
                    }))
                    .child(
                        icon(icons::FOLDER)
                            .size(px(crate::surface_chrome::ICON_SIZE))
                            .text_color(theme.text_muted),
                    ),
            )
            .child(
                toolbar_button(
                    "files-toggle-word-wrap",
                    if self.preview.word_wrap() {
                        "Disable word wrap"
                    } else {
                        "Enable word wrap"
                    },
                    theme,
                )
                .when(true, |element| crate::components::file_toolbar_selection(element, theme, self.preview.word_wrap()))
                .on_click(cx.listener(|this, _, window, cx| this.toggle_word_wrap(window, cx)))
                .child(
                    icon(icons::LIST)
                        .size(px(crate::surface_chrome::ICON_SIZE))
                        .text_color(if self.preview.word_wrap() {
                            theme.text
                        } else {
                            theme.text_muted
                        }),
                ),
            )
            .into_any_element()
    }

    fn markdown_web_link_handler(cx: &Context<Self>) -> super::markdown_preview::WebLinkHandler {
        let owner = cx.weak_entity();
        Rc::new(move |activation, cx| {
            let _ = owner.update(cx, |surface, cx| {
                let mut activation = activation.clone();
                activation.source_session = Some(surface.chat_id.clone());
                cx.emit(FilesEvent::OpenWebLink(activation));
            });
        })
    }

    fn prepare_markdown_preview(
        &mut self,
        path: &str,
        editor: Option<&Entity<super::editor::FileEditorState>>,
        cx: &mut Context<Self>,
    ) -> Option<Entity<super::markdown_preview::MarkdownPreview>> {
        if !self.preview.documents.get(path).is_some_and(|d| {
            d.show_markdown
                && !matches!(d.phase, DocumentPhase::Loading | DocumentPhase::Error(_))
                && d.file.as_ref().is_some_and(|f| f.text.is_some())
        }) {
            return None;
        }
        let document = self.preview.documents.get_mut(path).unwrap();
        let version = (
            document.generation,
            document.revision,
            document.loaded_hash.clone(),
        );
        let view = document
            .markdown
            .get_or_insert_with(|| {
                let owner = cx.weak_entity();
                let web_links = Self::markdown_web_link_handler(cx);
                cx.new(|cx| {
                    let mut view = super::markdown_preview::MarkdownPreview::new(
                        path.to_string(),
                        Rc::new(move |path, cx| {
                            let _ =
                                owner.update(cx, |surface, cx| surface.open_tree_file(path, cx));
                        }),
                        cx,
                    );
                    view.set_web_link_handler(web_links);
                    view
                })
            })
            .clone();
        let media_client = self
            .request_context
            .clone()
            .zip(self.state.read(cx).engine().cloned())
            .map(|(context, engine)| {
                (
                    WorkspaceFilesClient::new(engine, context),
                    document.file.as_ref().unwrap().checkout_id.clone(),
                )
            });
        let location = (
            self.request_context
                .as_ref()
                .and_then(|context| context.target_device_id.clone()),
            document.file.as_ref().unwrap().checkout_id.clone(),
        );
        view.update(cx, |view, cx| {
            view.media_client = media_client;
            view.editor = editor.map(|editor| editor.downgrade());
            view.activate(path, &location, cx);
        });
        if view.read(cx).version.as_ref() != Some(&version) {
            let source = editor
                .map(|editor| editor.read(cx).value().to_string())
                .unwrap_or_else(|| {
                    document
                        .file
                        .as_ref()
                        .and_then(|f| f.text.clone())
                        .unwrap_or_default()
                });
            let truncated = document.file.as_ref().is_some_and(|f| f.truncated);
            view.update(cx, |view, cx| {
                view.version = Some(version);
                view.set_source(source, truncated, cx);
            });
        }
        self.sync_markdown_comments(path, cx);
        Some(view)
    }

    pub(super) fn sync_active_markdown_comments(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.preview.active.clone() {
            self.sync_markdown_comments(&path, cx);
        }
    }

    fn sync_markdown_comments(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some(view) = self
            .preview
            .documents
            .get(path)
            .filter(|document| document.show_markdown)
            .and_then(|document| document.markdown.clone())
        else {
            return;
        };
        let comments = self.staged_file_comments(path, cx);
        let draft = self
            .preview
            .comment_draft
            .as_ref()
            .filter(|draft| draft.path == path && draft.key == self.chat_id)
            .map(|draft| (draft.line, draft.input.clone(), draft.editing_id.is_some()));
        let editing_id = self
            .preview
            .comment_draft
            .as_ref()
            .and_then(|draft| draft.editing_id.as_ref());
        let comments = comments
            .into_iter()
            .filter(|comment| Some(&comment.id) != editing_id)
            .collect();
        let owner = cx.weak_entity();
        view.update(cx, |view, cx| view.set_comments(owner, comments, draft, cx));
    }

    fn render_document_body(
        &mut self,
        path: &str,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.target_change_pending && super::image_preview::is_image(path) {
            return centered_state(
                "Workspace changed. Image preview suspended.",
                theme.text_muted,
            );
        }
        self.preview.images_visible = true;
        if let Some(view) = self
            .preview
            .documents
            .get(path)
            .and_then(|d| d.image.clone())
        {
            view.update(cx, |view, cx| view.activate(cx));
            return view.into_any_element();
        }
        self.apply_pending_external_reload(path, window, cx);
        if self.pending_editor_location.is_some() {
            self.preview.show_source_for(path);
        }
        let editor = self.ensure_editor(path, theme, window, cx);
        self.blame_check_stale(path, cx);
        if let Some(editor) = &editor
            && let Some((line, column)) = self.pending_editor_location.take()
        {
            editor.update(cx, |state, cx| {
                let offset = source_location_offset(state.value().as_ref(), line, column);
                state.set_selected_range(offset..offset, cx);
            });
        }
        if editor.is_none() && self.preview.list.item_count() > 0
            && self.preview.documents.get(path).is_some_and(|document| !matches!(document.phase, DocumentPhase::Loading))
            && let Some((line, _)) = self.pending_editor_location.take()
        {
            let index = (line.saturating_sub(1) as usize).min(self.preview.list.item_count() - 1);
            self.preview.list.scroll_to_reveal_item(index);
        }
        if let Some(editor) = &editor {
            self.sync_editor_comment_anchors(path, editor, cx);
        }
        if let Some(view) = self.prepare_markdown_preview(path, editor.as_ref(), cx) {
            return view.into_any_element();
        }

        let Some(document) = self.preview.documents.get(path) else {
            return gpui::Empty.into_any_element();
        };
        if matches!(document.phase, DocumentPhase::Loading) {
            return centered_state("Loading file…", theme.text_faint);
        }
        if let DocumentPhase::Error(error) = &document.phase {
            return centered_state(error.clone(), theme.danger_muted);
        }
        if let Some(editor) = editor {
            editor.update(cx, |state, _| {
                state.set_editor_style(super::editor_adapter::editor_style(theme));
            });
            let overlays = self.render_editor_comment_overlays(path, &editor, theme, cx);
            let action_bar = {
                let state = editor.read(cx);
                let selection = state.selected_range();
                if selection.is_empty() { None } else {
                    let input_bounds = state.input_bounds();
                    let (top, left) = state.range_to_bounds(&selection).map(|bounds| {
                        crate::components::code_ref::selection_action_position(bounds, input_bounds)
                    }).unwrap_or((px(12.0), px(12.0)));
                    Some(self.selection_actions(theme, top, left, cx))
                }
            };
            let click_editor = editor.clone();
            let blame_column = self.render_blame_column(&editor, theme, cx);
            let body = div()
                .id("files-editor-body")
                .on_mouse_down(gpui::MouseButton::Left, cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    if !event.modifiers.secondary() { return; }
                    let Some(provider) = this.preview.active.as_ref().and_then(|path| this.definition_providers.get(path)).cloned() else { return; };
                    if provider.take_navigation_handled() { provider.start_watch(cx); return; }
                    let editor = click_editor.read(cx);
                    if !super::editor::pointer_in_text(editor, event.position) { return; }
                    let cursor = editor.cursor();
                    let source = editor.value().to_string();
                    let path = this.preview.active.clone();
                    let click_editor = click_editor.clone();
                    let check = provider.check_identifier_at(source.clone(), cursor, cx);
                    cx.spawn(async move |surface, cx| {
                        if !check.await { return; }
                        let _ = surface.update(cx, |surface, cx| {
                            if surface.preview.active != path { return; }
                            let current = click_editor.read(cx);
                            if current.cursor() != cursor || current.value().as_ref() != source { return; }
                            provider.start_watch(cx);
                            if provider.is_indexing() {
                                surface.show_definition_notice("Indexing…".into(), true, cx);
                            } else {
                                surface.go_to_definition(cx);
                            }
                        });
                    }).detach();
                }))
                .flex_1()
                .min_w_0()
                .min_h_0()
                .relative()
                .overflow_hidden()
                .font_family(theme.font_mono.clone())
                .text_size(px(self.preview.editor_text_size()))
                .line_height(px(
                    (self.preview.editor_text_size() + 8.5).max(PREVIEW_LINE_HEIGHT)
                ))
                .child(super::editor::editor_element(&editor))
                .children(overlays)
                .children(action_bar);
            return match blame_column {
                Some(column) => div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(column)
                    .child(body)
                    .into_any_element(),
                None => body.into_any_element(),
            };
        }
        let Some(file) = document.file.as_ref() else {
            return centered_state("This file cannot be previewed.", theme.text_muted);
        };
        if file.text.is_none() {
            return centered_state(read_only_message(file.read_only_reason), theme.text_muted);
        }
        let truncated = file.truncated;
        let word_wrap = self.preview.word_wrap();
        let code_scroll = if word_wrap {
            div()
                .id("files-preview-code-scroll")
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .child(
                    list(
                        self.preview.list.clone(),
                        cx.processor(Self::render_preview_line),
                    )
                    .flex_1()
                    .min_h_0()
                    .with_sizing_behavior(ListSizingBehavior::Auto),
                )
        } else {
            let mut scroll = div()
                .id("files-preview-code-scroll")
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .overflow_x_scroll()
                .track_scroll(&self.preview.horizontal_scroll)
                .child(
                    div().flex_none().min_w_full().h_full().child(
                        list(
                            self.preview.list.clone(),
                            cx.processor(Self::render_preview_line),
                        )
                        .h_full()
                        .with_sizing_behavior(ListSizingBehavior::Infer),
                    ),
                );
            // GPUI otherwise maps a vertical wheel gesture to X for an x-only
            // scroller, preventing the list from receiving it.
            scroll.style().restrict_scroll_to_axis = Some(true);
            scroll
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .when(truncated, |element| {
                element.child(
                    div()
                        .h(px(28.0))
                        .flex_none()
                        .px(px(10.0))
                        .border_b_1()
                        .border_color(theme.border)
                        .bg(theme.warning.opacity(0.045))
                        .flex()
                        .items_center()
                        .text_size(px(10.0))
                        .text_color(theme.warning_muted)
                        .child("Large file preview is truncated and read-only."),
                )
            })
            .child(code_scroll.key_context("FilePreview").track_focus(&self.tree_focus).on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _, window, cx| window.focus(&this.tree_focus, cx))))
            .into_any_element()
    }

    fn render_editor_comment_overlays(
        &mut self,
        path: &str,
        editor: &Entity<super::editor::FileEditorState>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(layout) = editor.read_with(cx, |state, _| editor_overlay_layout(state)) else {
            return Vec::new();
        };
        let comments = self.staged_file_comments(path, cx);
        let comments_by_line = comments
            .iter()
            .map(|comment| (comment.line, comment.clone()))
            .collect::<HashMap<_, _>>();
        let (card_left, card_width) = editor_comment_overlay_horizontal(&layout);
        let mut overlays = Vec::with_capacity(layout.rows.len() + 1);
        for row in &layout.rows {
            let group: SharedString = format!("file-comment-gutter-{}-{}", path, row.line).into();
            let cell = div()
                .id(("file-comment-gutter", row.line as usize))
                .absolute()
                .left(px(0.0))
                .top(px(row.top))
                .w(px(layout.gutter_width))
                .h(px(layout.line_height))
                .flex()
                .items_center()
                .justify_center();
            if let Some(comment) = comments_by_line.get(&row.line) {
                let id = comment.id.clone();
                overlays.push(
                    cell.bg(theme.surface_card)
                        .cursor_pointer()
                        .role(gpui::Role::Button)
                        .aria_label(format!("Open comment on line {}", row.line))
                        .hover(|style| style.bg(crate::theme::wash(0.08)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_editor_comment(id.clone(), cx)
                        }))
                        .child(
                            icon(icons::CHAT_ROUND_LINE)
                                .size(px(10.5))
                                .text_color(theme.text_muted),
                        )
                        .into_any_element(),
                );
            } else {
                let target = path.to_string();
                let line = row.line;
                overlays.push(
                    cell.group(group.clone())
                        .cursor_pointer()
                        .role(gpui::Role::Button)
                        .aria_label(format!("Comment on line {line}"))
                        .hover(|style| style.bg(theme.surface_card))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_editor_comment_draft(target.clone(), line, window, cx)
                        }))
                        .child(
                            div()
                                .size(px(comments::COMMENT_ADDER_SIZE))
                                .when(true, |el| crate::components::file_reveal(el, theme, group))
                                .when(true, |el| crate::components::file_comment_action(el, theme, crate::components::FileCommentAction::Add))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon(icons::PLUS).size(px(11.0)).text_color(theme.on_solid)),
                        )
                        .into_any_element(),
                );
            }
        }

        let active_comment = self
            .preview
            .active_comment
            .as_deref()
            .and_then(|id| comments.iter().find(|comment| comment.id == id))
            .cloned();
        if let Some(comment) = active_comment
            && let Some(top) = editor_comment_overlay_top(
                &layout,
                comment.line,
                comments::card_height(&comment.body),
            )
        {
            overlays.push(
                self.render_editor_comment_card(comment, card_left, card_width, top, theme, cx),
            );
        } else if let Some(draft) = self
            .preview
            .comment_draft
            .as_ref()
            .filter(|draft| draft.path == path)
            && let Some(top) =
                editor_comment_overlay_top(&layout, draft.line, EDITOR_COMMENT_DRAFT_HEIGHT)
        {
            overlays.push(self.render_editor_comment_draft(
                draft.input.clone(),
                card_left,
                card_width,
                top,
                theme,
                cx,
            ));
        }
        overlays
    }

    fn render_editor_comment_card(
        &self,
        comment: ReviewComment,
        left: f32,
        width: f32,
        top: f32,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = &theme.for_popup();
        let group: SharedString = format!("file-comment-card-{}", comment.id).into();
        let id = comment.id.clone();
        let card = crate::popover::popover_card_flush(theme)
            .group(group.clone())
            .absolute()
            .left(px(left))
            .top(px(top))
            .w(px(width))
            .h(px(comments::card_height(&comment.body)))
            .flex()
            .flex_col()
            .font_family(theme.font_sans.clone())
            .px(px(Theme::SPACE_LG))
            .py(px(comments::CARD_PAD_V / 2.0))
            .child(
                div()
                    .h(px(comments::CARD_HEADER_HEIGHT))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        icon(icons::CHAT_ROUND_LINE)
                            .size(px(12.0))
                            .text_color(theme.text_faint),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(theme.font_mono.clone())
                            .text_size(px(11.0))
                            .text_color(theme.text_faint)
                            .child(SharedString::from(comment.location())),
                    )
                    .child(crate::comment_ui::render_comment_edit(
                        &comment,
                        group.clone(),
                        theme,
                        cx,
                        Self::edit_editor_comment,
                    ))
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "file-comment-remove-{}",
                                comment.id
                            )))
                            .size(px(16.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(true, |el| crate::components::file_comment_action(el, theme, crate::components::FileCommentAction::Remove))
                            .cursor_pointer()
                            .when(true, |el| crate::components::file_reveal(el, theme, group))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_editor_comment(&id, cx)
                            }))
                            .child(
                                icon(icons::CLOSE_CIRCLE)
                                    .size(px(12.0))
                                    .text_color(theme.text_muted),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .text_size(px(12.0))
                    .line_height(px(comments::CARD_LINE_HEIGHT))
                    .text_color(theme.text_dim)
                    .child(crate::components::code_block::inline_code(&comment.body, theme, theme.text_dim)),
            );
        crate::frost::frosted(crate::popover::CARD_RADIUS, crate::frost::MENU_BLUR, card)
            .into_any_element()
    }

    fn render_editor_comment_draft(
        &self,
        input: Entity<ComposerInput>,
        left: f32,
        width: f32,
        top: f32,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = &theme.for_popup();
        let card = crate::popover::popover_card_flush(theme)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.cancel_editor_comment(cx);
                }
            }))
            .absolute()
            .left(px(left))
            .top(px(top))
            .w(px(width))
            .h(px(EDITOR_COMMENT_DRAFT_HEIGHT))
            .flex()
            .flex_col()
            .font_family(theme.font_sans.clone())
            .px(px(Theme::SPACE_LG))
            .py(px(8.0))
            .child(
                div()
                    .h(px(48.0))
                    .flex_none()
                    .overflow_hidden()
                    .when(true, |el| crate::components::file_comment_input(el, theme))
                    .px(px(8.0))
                    .py(px(5.0))
                    .text_size(px(12.0))
                    .child(input.into_any_element()),
            )
            .child(
                div()
                    .h(px(28.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(6.0))
                    .child(
                        editor_comment_action("file-comment-cancel", "Cancel", false, theme)
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_editor_comment(cx))),
                    )
                    .child(
                        editor_comment_action(
                            "file-comment-commit",
                            if self
                                .preview
                                .comment_draft
                                .as_ref()
                                .is_some_and(|draft| draft.editing_id.is_some())
                            {
                                "Save"
                            } else {
                                "Comment"
                            },
                            true,
                            theme,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.commit_editor_comment(cx))),
                    ),
            );
        crate::frost::frosted(crate::popover::CARD_RADIUS, crate::frost::MENU_BLUR, card)
            .into_any_element()
    }

    fn ensure_editor(
        &mut self,
        path: &str,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Entity<super::editor::FileEditorState>> {
        let document = self.preview.documents.get(path)?;
        if let Some(editor) = document.editor.clone() {
            return Some(editor);
        }
        if !document.is_editable() {
            return None;
        }
        let text = document.file.as_ref()?.text.clone()?;
        let focus_editor = !document.show_markdown;
        let editor =
            super::editor::new_file_editor(text, path, self.preview.word_wrap, theme, window, cx);
        if let (Some(context), Some(engine)) = (self.request_context.clone(), self.state.read(cx).engine().cloned()) {
            let provider = super::definitions::SymbolDefinitionProvider::new(WorkspaceFilesClient::new(engine, context), path.to_owned());
            provider.set_editor(editor.downgrade());
            let surface = cx.weak_entity();
            let selection = provider.clone();
            self.definition_providers.retain(|path, _| self.preview.documents.contains_key(path));
            self.definition_providers.insert(path.to_owned(), provider.clone());
            editor.update(cx, |editor, _| {
                editor.lsp_mut().definition_provider = Some(provider);
                editor.lsp_mut().show_document = Some(Rc::new(move |_, _, cx| {
                    selection.mark_navigation_handled();
                    let from_line = selection.selected_origin_line();
                    let definitions = selection.selected().into_iter().map(|entry| (entry.path, entry.symbol)).collect();
                    surface.update(cx, |surface, cx| {
                        if let Some(from_path) = surface.preview.active.clone() {
                            cx.emit(FilesEvent::DefinitionCandidates { from_path, from_line: from_line.unwrap_or_else(|| surface.current_code_line(cx)), definitions });
                        }
                    }).is_ok()
                }));
            });
        }
        let event_path = path.to_string();
        let editor_events = super::editor::subscribe_to_changes(&editor, event_path, cx);
        let selection_path = path.to_owned();
        let editor_observer = cx.observe(&editor, move |surface, editor, cx| {
            surface.observe_code_ref_selection(&selection_path, &editor, cx);
        });
        if focus_editor {
            let focus = editor.focus_handle(cx);
            window.defer(cx, move |window, cx| focus.focus(window, cx));
        }
        let document = self.preview.documents.get_mut(path)?;
        document.editor = Some(editor.clone());
        document.editor_events = Some(editor_events);
        document.editor_observer = Some(editor_observer);
        let syntax = self.preview.highlights.get(path).and_then(|highlight| {
            let document = self.preview.documents.get(path)?;
            if document.content_hash() != Some(highlight.content_hash.as_str()) {
                return None;
            }
            Some((
                document.file.as_ref()?.text.clone()?,
                highlight.document.clone(),
            ))
        });
        if let Some((source, highlighted)) = syntax {
            super::editor_adapter::install_highlighter(&editor, source, highlighted, cx);
        }
        self.sync_editor_comment_anchors(path, &editor, cx);
        Some(editor)
    }

    fn render_preview_line(
        &mut self,
        index: usize,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(path) = self.preview.active.as_deref() else {
            return gpui::Empty.into_any_element();
        };
        let Some(document) = self.preview.documents.get(path) else {
            return gpui::Empty.into_any_element();
        };
        let Some(file) = document.file.as_ref() else {
            return gpui::Empty.into_any_element();
        };
        let Some(line) = document.lines.get(index) else {
            return gpui::Empty.into_any_element();
        };
        let theme = Theme::of(cx).clone();
        let word_wrap = self.preview.word_wrap();
        let spans = self
            .preview
            .highlights
            .get(path)
            .filter(|highlight| {
                file.content_hash.as_deref() == Some(highlight.content_hash.as_str())
            })
            .and_then(|highlight| highlight.document.lines.get(index))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mono = font(theme.font_mono.clone());
        let runs = crate::markdown::render::runs_for_syntax_line_with_plain(
            line.as_ref(),
            spans,
            &mono,
            theme.text.opacity(0.93),
            &theme,
        );
        let row_height = self.preview.line_height();
        div()
            .min_h(row_height)
            .flex_none()
            .flex()
            .when(word_wrap, |element| element.w_full().items_stretch())
            .when(!word_wrap, |element| {
                element.h(row_height).min_w_full().items_center()
            })
            .child(
                div()
                    .w(px(48.0))
                    .when(!word_wrap, |element| element.h_full())
                    .flex_none()
                    .pr(px(10.0))
                    .border_r_1()
                    .border_color(theme.border.opacity(0.55))
                    .flex()
                    .items_center()
                    .justify_end()
                    .font_family(theme.font_mono.clone())
                    .text_size(px(10.0))
                    .text_color(theme.text_faint.opacity(0.7))
                    .child((index + 1).to_string()),
            )
            .child(
                div()
                    .when(word_wrap, |element| {
                        element.flex_1().min_w_0().py(px(2.0)).whitespace_normal()
                    })
                    .pl(px(12.0))
                    .pr(px(18.0))
                    .when(!word_wrap, |element| element.whitespace_nowrap())
                    .font_family(theme.font_mono.clone())
                    // Same source `row_height` derives from; a second reading of
                    // the code size could drift from the geometry the glyphs
                    // are measured against.
                    .text_size(px(self.preview.preview_text_size()))
                    .child(gpui::StyledText::new(line.clone()).with_runs(runs)),
            )
            .into_any_element()
    }
}

fn editor_comment_overlay_top(
    layout: &EditorOverlayLayout,
    line: u32,
    card_height: f32,
) -> Option<f32> {
    let row = layout.rows.iter().find(|row| row.line == line)?;
    let preferred = row.top + layout.line_height;
    Some(preferred.clamp(0.0, (layout.viewport_height - card_height).max(0.0)))
}

fn editor_comment_overlay_horizontal(layout: &EditorOverlayLayout) -> (f32, f32) {
    let anchored_left =
        (layout.gutter_width - EDITOR_COMMENT_CARD_MARGIN).max(EDITOR_COMMENT_CARD_MARGIN);
    #[allow(clippy::manual_clamp)] // min/max maps NaN to the bound; clamp would return NaN
    let anchored_width = (layout.viewport_width - anchored_left - EDITOR_COMMENT_CARD_MARGIN)
        .min(EDITOR_COMMENT_CARD_WIDTH)
        .max(0.0);
    if anchored_width >= EDITOR_COMMENT_CARD_MIN_ANCHORED_WIDTH {
        (anchored_left, anchored_width)
    } else {
        (
            EDITOR_COMMENT_CARD_MARGIN,
            (layout.viewport_width - EDITOR_COMMENT_CARD_MARGIN * 2.0).max(0.0),
        )
    }
}

fn editor_comment_action(
    id: &'static str,
    label: &'static str,
    primary: bool,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    crate::components::file_comment_button(id, label, primary, theme)
}

fn centered_state(message: impl Into<SharedString>, color: gpui::Hsla) -> AnyElement {
    div()
        .flex_1()
        .flex()
        .items_center()
        .justify_center()
        .px(px(24.0))
        .text_center()
        .text_size(px(11.5))
        .text_color(color)
        .child(message.into())
        .into_any_element()
}

fn read_only_message(reason: Option<WorkspaceReadOnlyReason>) -> SharedString {
    match reason {
        Some(WorkspaceReadOnlyReason::Binary) => "Binary files cannot be previewed.",
        Some(WorkspaceReadOnlyReason::UnsupportedEncoding) => {
            "This file encoding is not supported."
        }
        Some(WorkspaceReadOnlyReason::Symlink) => "Symlink targets are read-only.",
        Some(WorkspaceReadOnlyReason::PermissionDenied) => "Permission denied.",
        Some(WorkspaceReadOnlyReason::TooLarge) => "This file is too large to preview.",
        Some(WorkspaceReadOnlyReason::MixedLineEndings) => {
            "Files with mixed line endings are read-only."
        }
        Some(WorkspaceReadOnlyReason::NotRegularFile) | None => "This file cannot be previewed.",
    }
    .into()
}

#[cfg(test)]
impl FilesSurface {
    #[cfg(test)]
    pub(crate) fn test_document_text(&self, path: &str) -> Option<String> {
        self.preview
            .documents
            .get(path)?
            .file
            .as_ref()?
            .text
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn test_document_phase(&self, path: &str) -> Option<String> {
        Some(format!("{:?}", self.preview.documents.get(path)?.phase))
    }

    /// Tests: the pending save finished or was discarded.
    pub(crate) fn test_clear_documents(&mut self, cx: &mut Context<Self>) {
        self.preview.documents.clear();
        cx.notify();
    }

    pub(crate) fn seed_pending_exit_test_document(&mut self, failed: bool) {
        let mut document = FileDocument::loading(DocumentKey {
            chat_id: "test".into(),
            checkout_id: None,
            path: "test.rs".into(),
        });
        document.revision = 1;
        document.phase = if failed {
            DocumentPhase::SaveFailed("offline".into())
        } else {
            DocumentPhase::Saving
        };
        self.preview.documents.insert("test.rs".into(), document);
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod markdown_buffer_tests;
