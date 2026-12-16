//! The multi-line editor: the entity, the element, the keys.
//!
//! The MODEL is in `editor.rs` and is tested without a screen. This file is the
//! part that cannot be: a gpui `Element` that lays itself out, shapes the lines
//! that are visible, paints the selection, the caret and the text, and turns
//! key presses and clicks into calls on the model.
//!
//! It follows `input.rs`'s single-line element closely on purpose. That one is
//! gpui's own example, worked over for this client; every awkward thing in it —
//! the input handler installed during paint, offsets translated into the DRAWN
//! text, the caret painted only when focused — is awkward for a reason, and the
//! reasons do not change by there being more than one line.
//!
//! WHAT IT DOES NOT DO, said plainly rather than left to be discovered:
//!
//!   * It does not WRAP. A long line scrolls sideways. A SQL statement that
//!     rewraps at the window's edge stops lining up, and lining up is what
//!     reading an indented statement depends on.
//!   * Its height is DERIVED from the content between three and sixteen lines,
//!     not dragged. A box that is one line is useless and one that is half the
//!     window leaves no result; a box that follows what is in it needs neither
//!     decision from anybody.
//!   * Input-method composition is handled on the CURRENT LINE only. The handler
//!     is given that line's text and offsets within it, which is what every
//!     IME needs to place its candidate window; a composition spanning a line
//!     break is not a thing that happens.

use gpui::prelude::*;
use gpui::{
    actions, fill, point, px, relative, size, App, Bounds, ClipboardItem, Context, Element,
    ElementId, ElementInputHandler, EntityInputHandler, FocusHandle, Focusable, GlobalElementId,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point,
    ShapedLine, SharedString, Style, TextRun, UTF16Selection, Window,
};

use crate::editor::{sql_line_runs, Doc, LineRuns, Pos};
use crate::i18n::Lang;
use crate::input::{InputColors, InputEvent, TextInput};
use crate::metrics::Metrics;
use crate::theme::Theme;

actions!(
    lode_editor,
    [
        Up,
        Down,
        SelectUp,
        SelectDown,
        PageUp,
        PageDown,
        WordLeft,
        WordRight,
        SelectWordLeft,
        SelectWordRight,
        DocStart,
        DocEnd,
        SelectHome,
        SelectEnd,
        Newline,
        Tab,
        Untab,
        Undo,
        Redo,
        DuplicateLine,
        ToggleComment,
        Run,
        RunNewTab,
        DeleteWordBack,
        DeleteWordForward,
        RunAtCaret,
        OpenFind,
        OpenReplace,
    ]
);

/// Bind the editor's keys. Called once, at start.
///
/// CONTEXT `Editor`, so none of these reach the grid's single letters and the
/// grid's `j`/`k`/`r` do not reach a statement being typed. The shared ones —
/// left, right, backspace, home, copy — are `lode_input`'s actions, bound
/// already and handled here as well: one action type, two handlers, rather than
/// two names for one keystroke.
pub fn bind_editor_keys(cx: &mut App) {
    use gpui::KeyBinding;
    const IN: Option<&str> = Some("Editor");
    cx.bind_keys([
        KeyBinding::new("up", Up, IN),
        KeyBinding::new("down", Down, IN),
        KeyBinding::new("shift-up", SelectUp, IN),
        KeyBinding::new("shift-down", SelectDown, IN),
        KeyBinding::new("pageup", PageUp, IN),
        KeyBinding::new("pagedown", PageDown, IN),
        KeyBinding::new("ctrl-left", WordLeft, IN),
        KeyBinding::new("ctrl-right", WordRight, IN),
        KeyBinding::new("ctrl-shift-left", SelectWordLeft, IN),
        KeyBinding::new("ctrl-shift-right", SelectWordRight, IN),
        KeyBinding::new("ctrl-home", DocStart, IN),
        KeyBinding::new("ctrl-end", DocEnd, IN),
        KeyBinding::new("shift-home", SelectHome, IN),
        KeyBinding::new("shift-end", SelectEnd, IN),
        KeyBinding::new("tab", Tab, IN),
        KeyBinding::new("shift-tab", Untab, IN),
        KeyBinding::new("ctrl-z", Undo, IN),
        KeyBinding::new("ctrl-shift-z", Redo, IN),
        KeyBinding::new("ctrl-y", Redo, IN),
        KeyBinding::new("ctrl-d", DuplicateLine, IN),
        KeyBinding::new("ctrl-backspace", DeleteWordBack, IN),
        KeyBinding::new("ctrl-delete", DeleteWordForward, IN),
        KeyBinding::new("ctrl-/", ToggleComment, IN),
        // Enter makes a line; ctrl-enter RUNS. The other way round would mean a
        // half-typed statement reaching the database on a reflex.
        KeyBinding::new("enter", Newline, IN),
        KeyBinding::new("ctrl-enter", Run, IN),
        KeyBinding::new("ctrl-shift-enter", RunNewTab, IN),
        // Alt-Enter: only the statement the caret is in. A file of twenty
        // statements is run one at a time far more often than all at once.
        KeyBinding::new("alt-enter", RunAtCaret, IN),
        KeyBinding::new("ctrl-f", OpenFind, IN),
        KeyBinding::new("ctrl-h", OpenReplace, IN),
    ]);
}

/// What the editor tells its owner.
pub enum EditorEvent {
    /// The text changed — the draft is kept in the tab, and the session keeps
    /// the draft.
    Changed,
    /// The word under the cursor changed, and this is it. The workspace answers
    /// with `set_candidates`; an empty word means "there is nothing to
    /// complete", which closes the list.
    WordAt(String),
    /// Ctrl-Enter: run what is in here.
    Run,
    /// Ctrl-Shift-Enter: run it in a tab of its own.
    RunNewTab,
    /// Alt-Enter: run the statement the caret is in — the whole text, and
    /// the caret's byte offset in it.
    RunAtCaret(String, usize),
    /// Escape with nothing of the editor's own in front: the workspace takes
    /// the keyboard back.
    Escaped,
}

/// Which language the highlighter should read the text as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavour {
    Sql,
    /// A document store's command: MongoDB's filter, Redis's line. JSON-ish.
    Json,
    /// No highlighting at all — a driver whose language this client has never
    /// been told about. One ink is honest; a SQL palette over something that is
    /// not SQL is a lie that reads as a bug.
    Plain,
}

/// Find, and replace, over the editor's text.
struct FindBar {
    what: gpui::Entity<TextInput>,
    with: gpui::Entity<TextInput>,
    /// Whether the replace row is shown (Ctrl-H) or only find (Ctrl-F).
    replacing: bool,
    /// How many there are, said beside the field: "no match" is an answer,
    /// and a bar that just does nothing on Enter is not.
    found: usize,
}

pub struct Editor {
    pub doc: Doc,
    pub focus_handle: FocusHandle,
    colors: InputColors,
    theme: Theme,
    scale: Metrics,
    flavour: Flavour,
    font: SharedString,
    /// The first visible line.
    scroll_top: usize,
    /// How far the text is scrolled SIDEWAYS, in pixels.
    ///
    /// Lines are not wrapped — a statement is read as the lines it was written
    /// in — so a long one has to be reachable some other way, and the way is
    /// the caret dragging the view after it. Without this the caret walked off
    /// the right edge and the text stayed where it was, which is a line nobody
    /// can edit past the width of the box.
    ///
    /// In PIXELS rather than columns because the font may be proportional and
    /// a column is then not a width.
    scroll_x: f32,
    /// Set during paint, for hit-testing a click.
    last_lines: Vec<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    last_rows: usize,
    selecting: bool,
    /// The range an input method is composing: which line, and the bytes of
    /// it. The LINE is kept because the offsets mean nothing on another one —
    /// a composition left marked while the cursor moved used to be applied to
    /// whatever line the cursor reached, cutting it mid-character.
    marked: Option<(usize, std::ops::Range<usize>)>,
    /// `#` starts a comment (MySQL, ClickHouse).
    hash_comments: bool,
    /// The find bar, while it is open.
    find: Option<FindBar>,
    /// What the bar's words are in.
    lang: Lang,
    /// The SQL runs of every line, and the hash of the text they are for.
    lexed: Option<(u64, Vec<LineRuns>)>,
    /// What the word under the cursor could become, and which one is chosen.
    ///
    /// The LIST comes from the workspace, which is the only thing that knows
    /// what this connection has; the word, the keys and the drawing are here,
    /// which is the only place that knows where the caret is.
    candidates: Vec<String>,
    candidate: usize,
    /// The word the candidates are FOR. A list that outlived the word it was
    /// asked about would complete to something nobody typed towards.
    asked_for: String,
    /// Whether somebody moved through the candidate list (see `on_newline`).
    picked: bool,
}

/// How tall the box is, in lines.
///
/// Derived from the content and clamped. A statement box of one line is what
/// this replaces; one as tall as its longest statement would leave no room for
/// the result the statement is for.
pub const MIN_ROWS: usize = 3;
pub const MAX_ROWS: usize = 16;

/// Where the window has to scroll to so the cursor is in it.
///
/// A pure function because it is the thing that goes wrong: a cursor moved
/// off-screen and a window that does not follow it is an editor typing into
/// nowhere, and it is invisible in any screenshot taken with a short statement.
pub fn scroll_to_show(top: usize, cursor_line: usize, rows: usize, lines: usize) -> usize {
    if rows == 0 {
        return 0;
    }
    // Never past the last page: a window below the text shows blank where the
    // text is.
    let highest = lines.saturating_sub(rows);
    let mut top = top.min(highest);
    if cursor_line < top {
        top = cursor_line;
    } else if cursor_line >= top + rows {
        top = cursor_line + 1 - rows;
    }
    top.min(highest)
}

impl Editor {
    pub fn new(
        text: &str,
        flavour: Flavour,
        colors: InputColors,
        theme: Theme,
        scale: Metrics,
        font: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> Self {
        Editor {
            doc: Doc::new(text),
            focus_handle: cx.focus_handle(),
            colors,
            theme,
            scale,
            flavour,
            font: font.into(),
            scroll_top: 0,
            scroll_x: 0.0,
            last_lines: Vec::new(),
            last_bounds: None,
            last_rows: MIN_ROWS,
            selecting: false,
            marked: None,
            hash_comments: false,
            lexed: None,
            find: None,
            lang: Lang::English,
            candidates: Vec::new(),
            candidate: 0,
            asked_for: String::new(),
            picked: false,
        }
    }

    /// What the word under the cursor could become, as the workspace answered.
    pub fn set_candidates(&mut self, word: &str, list: Vec<String>, cx: &mut Context<Self>) {
        // Only if the word is still the one that was asked about: the answer
        // arrives a frame later, and by then another letter may have been
        // typed.
        let now = self.doc.word_before_cursor().map(|(w, _)| w).unwrap_or_default();
        if now != word {
            return;
        }
        self.asked_for = word.to_string();
        // The word ITSELF is no candidate: offered, Enter after a fully typed
        // `from` replaced it with `from` and swallowed the new line.
        let w = word.to_lowercase();
        self.candidates = list.into_iter().filter(|c| c.to_lowercase() != w).collect();
        self.candidate = 0;
        self.picked = false;
        cx.notify();
    }

    fn close_candidates(&mut self) {
        self.candidates.clear();
        self.candidate = 0;
        self.picked = false;
        self.asked_for.clear();
    }

    /// Take the chosen candidate. `true` when there was one.
    fn accept_candidate(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(pick) = self.candidates.get(self.candidate).cloned() else { return false };
        self.close_candidates();
        self.doc.replace_word_before_cursor(&pick);
        // The word is now the one taken: not asked about again, or the list
        // reopened on it at once and the next Enter took it a second time.
        self.asked_for = pick;
        self.after_change(cx);
        true
    }

    pub fn text(&self) -> String {
        self.doc.text()
    }

    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.doc.set_text(text);
        self.scroll_top = 0;
        self.scroll_x = 0.0;
        cx.notify();
    }

    /// Take the keyboard, with the caret AT THE END of what is there.
    ///
    /// For a box that opens on an existing value: somebody who opened it
    /// means to carry on from where the text stops, and a caret parked at
    /// character zero means typing lands at the front of the value instead.
    pub fn focus_at_end(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_doc_end(false);
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub fn set_colors(&mut self, colors: InputColors, theme: Theme, cx: &mut Context<Self>) {
        self.colors = colors;
        self.theme = theme;
        cx.notify();
    }

    pub fn set_scale(&mut self, scale: Metrics, cx: &mut Context<Self>) {
        self.scale = scale;
        cx.notify();
    }

    /// What `run` should send: the SELECTION if there is one, the whole text
    /// otherwise.
    ///
    /// Running a selection is how a file of several statements is used at all,
    /// and it is the one feature of a query editor that cannot be worked around
    /// by retyping.
    pub fn to_run(&self) -> String {
        self.doc.selected_text().unwrap_or_else(|| self.doc.text())
    }

    pub fn rows(&self) -> usize {
        self.doc.line_count().clamp(MIN_ROWS, MAX_ROWS)
    }

    /// The composition, if it is on the cursor's line and still fits it.
    fn marked_here(&self) -> Option<std::ops::Range<usize>> {
        let (l, m) = self.marked.clone()?;
        let line = self.doc.lines().get(l)?;
        (l == self.doc.cursor().line
            && m.end <= line.len()
            && line.is_char_boundary(m.start)
            && line.is_char_boundary(m.end))
        .then_some(m)
    }

    fn after_change(&mut self, cx: &mut Context<Self>) {
        self.follow_cursor();
        self.marked = None;
        cx.emit(EditorEvent::Changed);
        // ASK about the word under the cursor. The workspace has the schema;
        // this has the word. An empty answer closes the list, which is what
        // moving off the end of a name should do.
        self.ask_word(cx);
        // The find bar's count follows the text, not only the bar's field.
        if let Some(q) = self.find.as_ref().map(|f| f.what.read(cx).text().to_string()) {
            let n = self.doc.count(&q);
            if let Some(f) = self.find.as_mut() {
                f.found = n;
            }
        }
        cx.notify();
    }

    /// Ask about the word before the cursor, if it is a different word.
    ///
    /// The list on screen is narrowed to what still FITS the new word while
    /// the answer is on its way: left as it was, it offered names for the
    /// word before, and Tab took one of them.
    fn ask_word(&mut self, cx: &mut Context<Self>) {
        let word = self.doc.word_before_cursor().map(|(w, _)| w).unwrap_or_default();
        if word == self.asked_for {
            return;
        }
        if word.is_empty() {
            self.close_candidates();
            cx.emit(EditorEvent::WordAt(word));
            return;
        }
        let w = word.to_lowercase();
        self.candidates.retain(|c| c.to_lowercase().starts_with(&w) && c.len() > word.len());
        self.candidate = self.candidate.min(self.candidates.len().saturating_sub(1));
        cx.emit(EditorEvent::WordAt(word));
    }

    fn after_move(&mut self, cx: &mut Context<Self>) {
        self.follow_cursor();
        // Moved OFF the word the list was for: the list goes. It stayed, and
        // Enter on another line took a name meant for the first one.
        if !self.candidates.is_empty() {
            let word = self.doc.word_before_cursor().map(|(w, _)| w).unwrap_or_default();
            if word != self.asked_for {
                self.close_candidates();
            }
        }
        cx.notify();
    }

    fn follow_cursor(&mut self) {
        self.scroll_top = scroll_to_show(
            self.scroll_top,
            self.doc.cursor().line,
            self.rows(),
            self.doc.line_count(),
        );
    }

    // ── the keys ────────────────────────────────────────────────────────────

    fn on_up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        // The LIST first, when one is open: up and down are how a popup is
        // driven everywhere, and the cursor is still reachable by escaping it.
        if !self.candidates.is_empty() {
            let n = self.candidates.len();
            self.candidate = (self.candidate + n - 1) % n;
            self.picked = true;
            cx.notify();
            return;
        }
        self.doc.move_up(false);
        self.after_move(cx);
    }
    fn on_down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        if !self.candidates.is_empty() {
            self.candidate = (self.candidate + 1) % self.candidates.len();
            self.picked = true;
            cx.notify();
            return;
        }
        self.doc.move_down(false);
        self.after_move(cx);
    }
    fn on_select_up(&mut self, _: &SelectUp, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_up(true);
        self.after_move(cx);
    }
    fn on_select_down(&mut self, _: &SelectDown, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_down(true);
        self.after_move(cx);
    }
    fn on_page_up(&mut self, _: &PageUp, _: &mut Window, cx: &mut Context<Self>) {
        let rows = self.rows() as isize;
        self.doc.move_page(-rows, false);
        self.after_move(cx);
    }
    fn on_page_down(&mut self, _: &PageDown, _: &mut Window, cx: &mut Context<Self>) {
        let rows = self.rows() as isize;
        self.doc.move_page(rows, false);
        self.after_move(cx);
    }
    fn on_word_left(&mut self, _: &WordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_word_left(false);
        self.after_move(cx);
    }
    fn on_word_right(&mut self, _: &WordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_word_right(false);
        self.after_move(cx);
    }
    fn on_select_word_left(&mut self, _: &SelectWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_word_left(true);
        self.after_move(cx);
    }
    fn on_select_word_right(&mut self, _: &SelectWordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_word_right(true);
        self.after_move(cx);
    }
    fn on_doc_start(&mut self, _: &DocStart, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_doc_start(false);
        self.after_move(cx);
    }
    fn on_doc_end(&mut self, _: &DocEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_doc_end(false);
        self.after_move(cx);
    }
    fn on_select_home(&mut self, _: &SelectHome, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_home(true);
        self.after_move(cx);
    }
    fn on_select_end(&mut self, _: &SelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_end(true);
        self.after_move(cx);
    }
    fn on_newline(&mut self, _: &Newline, _: &mut Window, cx: &mut Context<Self>) {
        // Enter takes a candidate only one somebody CHOSE, with up or down.
        // A list that merely opened while they typed is not a question Enter
        // answers: taking its first entry turned `users` into `users_archive`
        // at the end of a line. Tab takes the first one, as completion does.
        if self.picked && self.accept_candidate(cx) {
            return;
        }
        self.close_candidates();
        self.doc.newline();
        self.after_change(cx);
    }
    fn on_tab(&mut self, _: &Tab, _: &mut Window, cx: &mut Context<Self>) {
        if self.accept_candidate(cx) {
            return;
        }
        self.doc.tab();
        self.after_change(cx);
    }
    fn on_untab(&mut self, _: &Untab, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.untab();
        self.after_change(cx);
    }
    fn on_undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        if self.doc.undo() {
            self.after_change(cx);
        }
    }
    fn on_redo(&mut self, _: &Redo, _: &mut Window, cx: &mut Context<Self>) {
        if self.doc.redo() {
            self.after_change(cx);
        }
    }
    fn on_duplicate(&mut self, _: &DuplicateLine, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.duplicate_line();
        self.after_change(cx);
    }
    fn on_toggle_comment(&mut self, _: &ToggleComment, _: &mut Window, cx: &mut Context<Self>) {
        // The comment marker is the LANGUAGE's, not this file's opinion.
        let prefix = match self.flavour {
            Flavour::Sql => "--",
            Flavour::Json | Flavour::Plain => "//",
        };
        self.doc.toggle_comment(prefix);
        self.after_change(cx);
    }
    fn on_run(&mut self, _: &Run, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(EditorEvent::Run);
    }
    fn on_run_new_tab(&mut self, _: &RunNewTab, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(EditorEvent::RunNewTab);
    }
    fn on_run_at_caret(&mut self, _: &RunAtCaret, _: &mut Window, cx: &mut Context<Self>) {
        let at = self.doc.offset_of(self.doc.cursor());
        cx.emit(EditorEvent::RunAtCaret(self.doc.text(), at));
    }

    // The shared ones, by `lode_input`'s action types.
    fn on_left(&mut self, _: &crate::input::Left, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_left(false);
        self.after_move(cx);
    }
    fn on_right(&mut self, _: &crate::input::Right, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_right(false);
        self.after_move(cx);
    }
    fn on_select_left(&mut self, _: &crate::input::SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_left(true);
        self.after_move(cx);
    }
    fn on_select_right(&mut self, _: &crate::input::SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_right(true);
        self.after_move(cx);
    }
    fn on_home(&mut self, _: &crate::input::Home, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_home(false);
        self.after_move(cx);
    }
    fn on_end(&mut self, _: &crate::input::End, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.move_end(false);
        self.after_move(cx);
    }
    fn on_select_all(&mut self, _: &crate::input::SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.select_all();
        cx.notify();
    }
    fn on_backspace(&mut self, _: &crate::input::Backspace, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.backspace();
        self.after_change(cx);
    }
    fn on_delete(&mut self, _: &crate::input::Delete, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.delete();
        self.after_change(cx);
    }
    fn on_delete_word_back(&mut self, _: &DeleteWordBack, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.delete_word_back();
        self.after_change(cx);
    }
    fn on_delete_word_forward(&mut self, _: &DeleteWordForward, _: &mut Window, cx: &mut Context<Self>) {
        self.doc.delete_word_forward();
        self.after_change(cx);
    }
    fn on_copy(&mut self, _: &crate::input::Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.doc.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }
    fn on_cut(&mut self, _: &crate::input::Cut, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.doc.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.doc.delete_selection();
            self.after_change(cx);
        }
    }
    fn on_paste(&mut self, _: &crate::input::Paste, _: &mut Window, cx: &mut Context<Self>) {
        // The WHOLE text, newlines and all. This is the box those newlines were
        // being thrown away in.
        if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
            self.doc.insert(&text);
            self.after_change(cx);
        }
    }

    // ── the mouse ───────────────────────────────────────────────────────────

    /// Which position a point in the element is over.
    fn pos_for_point(&self, p: Point<Pixels>) -> Pos {
        let Some(bounds) = self.last_bounds else { return self.doc.cursor() };
        let line_h = f32::from(self.scale.line_h()).max(1.0);
        let dy = (f32::from(p.y) - f32::from(bounds.top())).max(0.0);
        let row = (dy / line_h) as usize;
        let line = (self.scroll_top + row).min(self.doc.line_count() - 1);
        // The pointer is over the SCROLLED text, so where it lands in the
        // line is further along by however far the view has moved.
        let x = p.x - bounds.left() - px(self.gutter_w()) + px(self.scroll_x);
        let byte = match self.last_lines.get(row) {
            // `closest_index_for_x` rather than `index_for_x`: a click past the
            // end of a line has no index, and the answer somebody means by it
            // is the end of that line.
            Some(shaped) => shaped.closest_index_for_x(x),
            None => 0,
        };
        self.doc.clamp(Pos::new(line, byte))
    }

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle);
        let p = self.pos_for_point(ev.position);
        // Shift-click extends, as it does everywhere.
        self.doc.place(p, ev.modifiers.shift);
        self.selecting = true;
        cx.notify();
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selecting {
            return;
        }
        let p = self.pos_for_point(ev.position);
        self.doc.place(p, true);
        cx.notify();
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.selecting = false;
        cx.notify();
    }

    /// The width of the line-number column.
    ///
    /// Wide enough for the LAST line's number, so the text does not shift
    /// sideways as a statement grows past nine lines.
    fn gutter_w(&self) -> f32 {
        let digits = self.doc.line_count().to_string().len().max(2) as f32;
        (f32::from(self.scale.small()) * 0.62 * digits + self.scale.cell_pad() * 2.0).round()
    }

    pub fn set_lang(&mut self, lang: Lang) {
        self.lang = lang;
    }

    /// Open the bar, with the selection (one line of it) as what to find.
    fn open_find(&mut self, replacing: bool, window: &mut Window, cx: &mut Context<Self>) {
        let seed = self.doc.selected_text().filter(|t| !t.contains('\n'));
        if self.find.is_none() {
            let colors = self.colors;
            let (pf, pr) = (self.lang.tr("find.what"), self.lang.tr("find.with"));
            let what = cx.new(|cx| TextInput::new(cx, pf, colors));
            let with = cx.new(|cx| TextInput::new(cx, pr, colors));
            cx.subscribe(&what, |this, input, ev: &InputEvent, cx| {
                let q = input.read(cx).text().to_string();
                match ev {
                    // As it is typed: the count, and the first match from
                    // where the caret was.
                    InputEvent::Changed => {
                        if let Some(f) = this.find.as_mut() {
                            f.found = this.doc.count(&q);
                        }
                        if this.doc.selection().is_some() {
                            let start = this.doc.selection().map(|(a, _)| a).unwrap_or_default();
                            this.doc.place(start, false);
                        }
                        this.doc.find_next(&q);
                    }
                    InputEvent::Submit => {
                        this.doc.find_next(&q);
                    }
                }
                this.after_move(cx);
            })
            .detach();
            cx.subscribe(&with, |this, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Submit) {
                    this.replace_one(cx);
                }
            })
            .detach();
            self.find = Some(FindBar { what, with, replacing, found: 0 });
        }
        if let Some(f) = self.find.as_mut() {
            f.replacing |= replacing;
            let what = f.what.clone();
            if let Some(seed) = seed {
                what.update(cx, |w, cx| w.set_text(seed, cx));
            }
            let q = what.read(cx).text().to_string();
            if let Some(f) = self.find.as_mut() {
                f.found = self.doc.count(&q);
            }
            window.focus(&what.read(cx).focus_handle.clone());
        }
        cx.notify();
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find = None;
        window.focus(&self.focus_handle);
        cx.notify();
    }

    fn find_query(&self, cx: &App) -> Option<(String, String)> {
        let f = self.find.as_ref()?;
        Some((f.what.read(cx).text().to_string(), f.with.read(cx).text().to_string()))
    }

    fn replace_one(&mut self, cx: &mut Context<Self>) {
        let Some((q, w)) = self.find_query(cx) else { return };
        self.doc.replace_next(&q, &w);
        if let Some(f) = self.find.as_mut() {
            f.found = self.doc.count(&q);
        }
        self.after_change(cx);
    }

    fn replace_all(&mut self, cx: &mut Context<Self>) {
        let Some((q, w)) = self.find_query(cx) else { return };
        self.doc.replace_all(&q, &w);
        if let Some(f) = self.find.as_mut() {
            f.found = self.doc.count(&q);
        }
        self.after_change(cx);
    }

    /// The bar, at the top right, over the text.
    fn find_el(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        use crate::widgets::{btn, Btn};
        let f = self.find.as_ref()?;
        let (t, ms) = (&self.theme, self.scale);
        let count = if f.what.read(cx).text().is_empty() {
            String::new()
        } else if f.found == 0 {
            self.lang.tr("find.none").to_string()
        } else {
            self.lang.tr("find.count").replace("{n}", &f.found.to_string())
        };
        let field = |e: &gpui::Entity<TextInput>| {
            gpui::div()
                .w(px(ms.base() * 14.0))
                .h(px(ms.control_h()))
                .px_1()
                .border_1()
                .border_color(t.border())
                .bg(t.base())
                .child(e.clone())
        };
        let mut find_row = gpui::div()
            .flex()
            .items_center()
            .gap_1()
            .child(field(&f.what))
            .child(
                gpui::div()
                    .w(px(ms.base() * 5.0))
                    .text_size(ms.small())
                    .text_color(if f.found == 0 { t.error() } else { t.muted() })
                    .child(SharedString::from(count)),
            )
            .child(
                btn(t, ms, "find-next", self.lang.tr("find.next"), Btn::Quiet).on_click(cx.listener(
                    |this, _, _, cx| {
                        if let Some((q, _)) = this.find_query(cx) {
                            this.doc.find_next(&q);
                            this.after_move(cx);
                        }
                    },
                )),
            )
            .child(
                btn(t, ms, "find-close", "\u{f00d}", Btn::Quiet)
                    // A glyph on its own, at the size of an action rather than
                    // of the words beside it: at the small text size the cross
                    // was a speck.
                    .text_size(ms.action())
                    .on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))),
            );
        if !f.replacing {
            find_row = find_row.child(
                btn(t, ms, "find-show-replace", self.lang.tr("find.replace"), Btn::Quiet).on_click(
                    cx.listener(|this, _, _, cx| {
                        if let Some(f) = this.find.as_mut() {
                            f.replacing = true;
                        }
                        cx.notify();
                    }),
                ),
            );
        }
        let mut bar = gpui::div()
            .absolute()
            .top_0()
            .right_0()
            .p_1()
            .flex()
            .flex_col()
            .gap_1()
            .bg(t.raised())
            .border_1()
            .border_color(t.accent())
            .occlude()
            // Escape closes the bar and gives the keyboard back to the text.
            .on_action(cx.listener(|this, _: &crate::app::Escape, window, cx| {
                this.close_find(window, cx);
            }))
            .child(find_row);
        if f.replacing {
            bar = bar.child(
                gpui::div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(field(&f.with))
                    .child(
                        btn(t, ms, "find-replace-one", self.lang.tr("find.replace"), Btn::Quiet)
                            .on_click(cx.listener(|this, _, _, cx| this.replace_one(cx))),
                    )
                    .child(
                        btn(t, ms, "find-replace-all", self.lang.tr("find.replace_all"), Btn::Quiet)
                            .on_click(cx.listener(|this, _, _, cx| this.replace_all(cx))),
                    ),
            );
        }
        Some(bar)
    }

    /// Whether `#` starts a comment in this editor's dialect.
    pub fn set_hash_comments(&mut self, on: bool) {
        self.hash_comments = on;
        self.lexed = None;
    }

    /// The SQL runs of every line, from a cache that is good while the text
    /// is the same. Lexing the whole text is what makes a multi-line comment
    /// right; doing it once per CHANGE rather than per frame is what keeps a
    /// long script from costing a lex every time the caret blinks.
    fn sql_lines(&mut self) -> &[LineRuns] {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.doc.lines().hash(&mut h);
        let key = h.finish();
        if self.lexed.as_ref().map(|(k, _)| *k) != Some(key) {
            let runs = sql_line_runs(self.doc.lines(), self.hash_comments);
            self.lexed = Some((key, runs));
        }
        self.lexed.as_ref().map(|(_, r)| r.as_slice()).unwrap_or(&[])
    }

    fn runs_for(&self, n: usize, line: &str) -> Vec<TextRun> {
        let font = gpui::Font {
            family: self.font.clone(),
            features: Default::default(),
            fallbacks: None,
            weight: Default::default(),
            style: Default::default(),
        };
        let one = |len: usize, color: gpui::Rgba| TextRun {
            len,
            font: font.clone(),
            color: color.into(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        if line.is_empty() {
            return Vec::new();
        }
        match self.flavour {
            Flavour::Plain => vec![one(line.len(), self.colors.text)],
            Flavour::Sql => {
                let lexed = self.lexed.as_ref().and_then(|(_, r)| r.get(n));
                match lexed {
                    // Only when it still COVERS the line: a stale cache is a
                    // wrong colour at worst, never a run past the text.
                    Some(r) if r.iter().map(|(l, _)| *l).sum::<usize>() == line.len() => r
                        .iter()
                        .map(|(len, role)| one(*len, self.theme.sql_role(*role)))
                        .collect(),
                    _ => vec![one(line.len(), self.colors.text)],
                }
            }
            Flavour::Json => crate::workspace::json_runs(line)
                .into_iter()
                .map(|(len, role)| one(len, self.theme.json_role(role)))
                .collect(),
        }
    }
}

impl gpui::EventEmitter<EditorEvent> for Editor {}
impl gpui::EventEmitter<InputEvent> for Editor {}

impl Focusable for Editor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Editor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The find bar is BESIDE the text's key context, not inside it: inside,
        // the editor's own keys (Enter is a new line, Ctrl-Z an undo of the
        // statement) would act on the statement while somebody typed in the
        // bar's field.
        let find = self.find_el(cx);
        let text = gpui::div()
            .flex()
            .key_context("Editor")
            .track_focus(&self.focus_handle(cx))
            .cursor(gpui::CursorStyle::IBeam)
            // THE WHEEL MOVES IT. Until now the view followed the CARET and
            // nothing else, so a document longer than sixteen rows could be
            // read only by walking the cursor down it — and in a card the
            // text below the fold looked simply unreachable.
            .on_scroll_wheel(cx.listener(|this, ev: &gpui::ScrollWheelEvent, window, cx| {
                let line_h = f32::from(this.scale.line_h()).max(1.0);
                let dy = match ev.delta {
                    gpui::ScrollDelta::Lines(p) => p.y,
                    gpui::ScrollDelta::Pixels(p) => f32::from(p.y) / line_h,
                };
                if dy == 0.0 {
                    return;
                }
                // Three lines a notch, the step every other list here moves
                // by. Down the page is a NEGATIVE delta.
                let step = (dy * 3.0).round() as isize;
                let last = this.doc.line_count().saturating_sub(1);
                let now = this.scroll_top as isize - step;
                this.scroll_top = now.clamp(0, last as isize) as usize;
                let _ = window;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &crate::app::Escape, window, cx| {
                // The LIST first: escape is how a popup is dismissed, and the
                // window's own escape still works once there is none.
                if !this.candidates.is_empty() {
                    this.close_candidates();
                    cx.notify();
                    return;
                }
                // Nothing of ours to dismiss: give the keyboard back, so the
                // grid's keys work again without reaching for the pointer.
                let _ = window;
                cx.emit(EditorEvent::Escaped);
            }))
            .on_action(cx.listener(Self::on_up))
            .on_action(cx.listener(Self::on_down))
            .on_action(cx.listener(Self::on_select_up))
            .on_action(cx.listener(Self::on_select_down))
            .on_action(cx.listener(Self::on_page_up))
            .on_action(cx.listener(Self::on_page_down))
            .on_action(cx.listener(Self::on_word_left))
            .on_action(cx.listener(Self::on_word_right))
            .on_action(cx.listener(Self::on_select_word_left))
            .on_action(cx.listener(Self::on_select_word_right))
            .on_action(cx.listener(Self::on_doc_start))
            .on_action(cx.listener(Self::on_doc_end))
            .on_action(cx.listener(Self::on_select_home))
            .on_action(cx.listener(Self::on_select_end))
            .on_action(cx.listener(Self::on_newline))
            .on_action(cx.listener(Self::on_tab))
            .on_action(cx.listener(Self::on_untab))
            .on_action(cx.listener(Self::on_undo))
            .on_action(cx.listener(Self::on_redo))
            .on_action(cx.listener(Self::on_duplicate))
            .on_action(cx.listener(Self::on_toggle_comment))
            .on_action(cx.listener(Self::on_run))
            .on_action(cx.listener(Self::on_run_new_tab))
            .on_action(cx.listener(Self::on_run_at_caret))
            .on_action(cx.listener(Self::on_left))
            .on_action(cx.listener(Self::on_right))
            .on_action(cx.listener(Self::on_select_left))
            .on_action(cx.listener(Self::on_select_right))
            .on_action(cx.listener(Self::on_home))
            .on_action(cx.listener(Self::on_end))
            .on_action(cx.listener(Self::on_select_all))
            .on_action(cx.listener(Self::on_backspace))
            .on_action(cx.listener(Self::on_delete))
            .on_action(cx.listener(Self::on_delete_word_back))
            .on_action(cx.listener(Self::on_delete_word_forward))
            .on_action(cx.listener(Self::on_copy))
            .on_action(cx.listener(Self::on_cut))
            .on_action(cx.listener(Self::on_paste))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_action(cx.listener(|this, _: &OpenFind, window, cx| this.open_find(false, window, cx)))
            .on_action(cx.listener(|this, _: &OpenReplace, window, cx| this.open_find(true, window, cx)))
            .size_full()
            .relative()
            .child(EditorElement { editor: cx.entity() })
            .children(self.candidates_el(cx));
        gpui::div().size_full().relative().child(text).children(find)
    }
}

impl Editor {
    /// The candidate list, under the caret.
    ///
    /// Positioned from the CARET rather than from the element's corner: a
    /// popup at the corner is a popup somebody has to look away to read, and
    /// the word it is about is where the caret is. The x comes from the shaped
    /// line, which is the same measurement the caret itself is drawn from, so
    /// the two cannot disagree.
    fn candidates_el(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        if self.candidates.is_empty() {
            return None;
        }
        let (t, ms) = (&self.theme, self.scale);
        let cursor = self.doc.cursor();
        let row = cursor.line.checked_sub(self.scroll_top)?;
        let x = self
            .last_lines
            .get(row)
            .map(|l| f32::from(l.x_for_index(cursor.byte)))
            .unwrap_or(0.0);
        let line_h = f32::from(ms.line_h());
        let mut list = gpui::div()
            .absolute()
            .left(px(self.gutter_w() + x))
            // Under the line the caret is on, not over it.
            .top(px(line_h * (row + 1) as f32))
            .w(px(ms.base() * 20.0))
            .flex()
            .flex_col()
            .bg(t.raised())
            .border_1()
            .border_color(t.accent())
            .occlude();
        for (n, c) in self.candidates.iter().enumerate() {
            let on = n == self.candidate;
            let pick = c.clone();
            list = list.child(
                gpui::div()
                    .id(gpui::SharedString::from(format!("cand-{n}")))
                    .px_1()
                    .text_size(ms.small())
                    .text_color(if on { t.fg() } else { t.muted() })
                    .when(on, |d| d.bg(t.selected_mark()))
                    .cursor_pointer()
                    .hover(|d| d.bg(t.hover_mark()))
                    .child(gpui::SharedString::from(c.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.close_candidates();
                        this.doc.replace_word_before_cursor(&pick);
                        this.after_change(cx);
                    })),
            );
        }
        Some(list)
    }
}

/// The element: the only part that cannot be tested without a screen.
struct EditorElement {
    editor: gpui::Entity<Editor>,
}

struct Prepaint {
    lines: Vec<ShapedLine>,
    numbers: Vec<ShapedLine>,
    gutter: f32,
    quads: Vec<PaintQuad>,
    cursor: Option<PaintQuad>,
    /// How far sideways this frame was drawn, so the editor remembers it for
    /// the next one and for hit-testing.
    scroll_x: f32,
}

impl IntoElement for EditorElement {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for EditorElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let ed = self.editor.read(cx);
        let rows = ed.rows();
        let line_h = f32::from(ed.scale.line_h());
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = px(line_h * rows as f32).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        // The lex is brought up to date FIRST, while the editor can still be
        // written to; everything after reads it.
        self.editor.update(cx, |e, _| {
            if e.flavour == Flavour::Sql {
                e.sql_lines();
            }
        });
        let ed = self.editor.read(cx);
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_h = px(f32::from(ed.scale.line_h()));
        let rows = ed.rows();
        let top = ed.scroll_top;
        let gutter = ed.gutter_w();
        let cursor = ed.doc.cursor();
        let selection = ed.doc.selection();
        let number_font = gpui::Font {
            family: ed.font.clone(),
            features: Default::default(),
            fallbacks: None,
            weight: Default::default(),
            style: Default::default(),
        };

        // HOW FAR SIDEWAYS. Worked out from the caret before anything is
        // drawn, so the view has already followed it by the time this frame
        // is painted rather than a frame later.
        //
        // The cursor's line is shaped twice on the frames where it is
        // visible — once here and once in the loop — which is one line of
        // text shaping and buys the caret never leaving the box.
        let view_w = (f32::from(bounds.size.width) - gutter).max(1.0);
        // Two characters of room, so the caret is never hard against an edge
        // with the next keystroke already off it.
        let pad = f32::from(font_size) * 1.2;
        let mut scroll_x = ed.scroll_x.max(0.0);
        if let Some(text) = ed.doc.lines().get(cursor.line) {
            let runs = ed.runs_for(cursor.line, text);
            let shaped = window.text_system().shape_line(
                SharedString::from(text.clone()),
                font_size,
                &runs,
                None,
            );
            let caret_x = f32::from(shaped.x_for_index(cursor.byte));
            if caret_x - scroll_x > view_w - pad {
                scroll_x = caret_x - view_w + pad;
            }
            if caret_x < scroll_x + pad {
                scroll_x = (caret_x - pad).max(0.0);
            }
        }
        // Back to the left edge when nothing needs the room: a short line
        // drawn at an offset looks like text that has gone missing.
        let widest = (0..rows)
            .filter_map(|r| ed.doc.lines().get(top + r))
            .map(|l| l.len())
            .max()
            .unwrap_or(0);
        if widest == 0 {
            scroll_x = 0.0;
        }
        let shift = px(-scroll_x);

        let mut lines = Vec::new();
        let mut numbers = Vec::new();
        let mut quads = Vec::new();
        let mut caret = None;

        for row in 0..rows {
            let n = top + row;
            let Some(text) = ed.doc.lines().get(n) else { break };
            let runs = ed.runs_for(n, text);
            let shaped = window.text_system().shape_line(
                SharedString::from(text.clone()),
                font_size,
                &runs,
                None,
            );
            let y = bounds.top() + line_h * row as f32;

            // The SELECTION, per line: the part of this line that is inside it.
            if let Some((from, to)) = selection {
                if n >= from.line && n <= to.line {
                    let start = if n == from.line { from.byte } else { 0 };
                    let end = if n == to.line { to.byte } else { text.len() };
                    let x0 = bounds.left() + px(gutter) + shift + shaped.x_for_index(start);
                    let x1 = bounds.left() + px(gutter) + shift + shaped.x_for_index(end);
                    // A line selected whole but EMPTY still shows: a zero-width
                    // mark says nothing, and the line break is part of what was
                    // selected.
                    let x1 = if end == start && n != to.line { x0 + font_size * 0.5 } else { x1 };
                    quads.push(fill(
                        Bounds::from_corners(point(x0, y), point(x1, y + line_h)),
                        ed.colors.selection,
                    ));
                }
            }

            if n == cursor.line {
                let x = bounds.left() + px(gutter) + shift + shaped.x_for_index(cursor.byte);
                caret = Some(fill(
                    Bounds::new(point(x, y), size(px(1.5), line_h)),
                    ed.colors.cursor,
                ));
            }

            // The number, in its own shaped line so it can be painted in the
            // gutter at the same baseline as its text.
            let label = SharedString::from((n + 1).to_string());
            let num_run = TextRun {
                len: label.len(),
                font: number_font.clone(),
                color: ed.theme.row_number().into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            numbers.push(window.text_system().shape_line(
                label,
                font_size,
                &[num_run],
                None,
            ));
            lines.push(shaped);
        }

        Prepaint { lines, numbers, gutter, quads, cursor: caret, scroll_x }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.editor.read(cx).focus_handle.clone();
        window.handle_input(&focus, ElementInputHandler::new(bounds, self.editor.clone()), cx);

        let line_h = px(f32::from(self.editor.read(cx).scale.line_h()));
        for quad in prepaint.quads.drain(..) {
            window.paint_quad(quad);
        }
        let gutter = px(prepaint.gutter);
        let shift = px(-prepaint.scroll_x);
        for (row, line) in prepaint.lines.iter().enumerate() {
            let y = bounds.top() + line_h * row as f32;
            let _ = line.paint(point(bounds.left() + gutter + shift, y), line_h, window, cx);
        }
        for (row, num) in prepaint.numbers.iter().enumerate() {
            let y = bounds.top() + line_h * row as f32;
            // Right-aligned in the gutter, so the digits line up as the numbers
            // grow a place.
            let x = bounds.left() + gutter - num.width - px(4.0);
            let _ = num.paint(point(x, y), line_h, window, cx);
        }
        // The caret only where the focus is, or two editors would appear to be
        // taking input at once.
        if focus.is_focused(window) {
            if let Some(caret) = prepaint.cursor.take() {
                window.paint_quad(caret);
            }
        }

        let lines = std::mem::take(&mut prepaint.lines);
        let rows = lines.len();
        let scroll_x = prepaint.scroll_x;
        self.editor.update(cx, |ed, _| {
            ed.last_lines = lines;
            ed.last_bounds = Some(bounds);
            ed.last_rows = rows;
            ed.scroll_x = scroll_x;
        });
    }
}

/// Input-method support, over the CURRENT LINE.
///
/// The same shape as `input.rs`'s, with one difference that matters: the offsets
/// an IME works in are relative to the text it was given, and the text given
/// here is the line the cursor is on. A composition that spanned a line break
/// is not a thing that happens, and pretending to support one would mean
/// translating every offset through the whole document for no gain.
impl EntityInputHandler for Editor {
    fn text_for_range(
        &mut self,
        range: std::ops::Range<usize>,
        adjusted: &mut Option<std::ops::Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let line = self.doc.lines().get(self.doc.cursor().line)?.clone();
        // In ORDER, whatever was asked: a reversed range sliced as given
        // panicked the window.
        let (a, b) = (range.start.min(range.end), range.start.max(range.end));
        let start = utf16_to_byte(&line, a);
        let end = utf16_to_byte(&line, b);
        if start != range.start || end != range.end {
            *adjusted = Some(byte_to_utf16(&line, start)..byte_to_utf16(&line, end));
        }
        Some(line[start..end].to_string())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let line = self.doc.lines().get(self.doc.cursor().line)?;
        let here = byte_to_utf16(line, self.doc.cursor().byte);
        let (start, end) = match self.doc.selection() {
            Some((a, b)) if a.line == b.line && a.line == self.doc.cursor().line => {
                (byte_to_utf16(line, a.byte), byte_to_utf16(line, b.byte))
            }
            _ => (here, here),
        };
        Some(UTF16Selection { range: start..end, reversed: false })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<std::ops::Range<usize>> {
        let line = self.doc.lines().get(self.doc.cursor().line)?;
        let m = self.marked_here()?;
        Some(byte_to_utf16(line, m.start)..byte_to_utf16(line, m.end))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = None;
        self.doc.end_composition();
    }

    /// The COMMIT of a composition, or plain typed text.
    ///
    /// With no range, the text replaces what is being composed. Inserting it
    /// at the cursor instead — what this did — left the composition in place
    /// and put the committed text after it: every word typed through an
    /// input method appeared twice.
    fn replace_text_in_range(
        &mut self,
        range: Option<std::ops::Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let l = self.doc.cursor().line;
        let Some(line) = self.doc.lines().get(l).cloned() else { return };
        let composing = self.marked_here().is_some();
        let span = ime_span(&line, range, self.marked_here(), None);
        if let Some(sp) = span {
            self.doc.place_char(Pos::new(l, sp.start), false);
            self.doc.place_char(Pos::new(l, sp.end), true);
        }
        // The commit of a composition joins it as ONE undo step; anything else
        // is typing, which joins the word it is part of.
        if composing {
            self.doc.compose(text);
            // The composition is OVER: the next one is a new undo step, even
            // with nothing in between.
            self.doc.end_composition();
        } else {
            self.doc.type_text(text);
        }
        // The same ending as a key that edits: this is where TYPED text
        // arrives, so it is where the word under the cursor is asked about.
        // It was not, and completion never opened while somebody typed.
        self.after_change(cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<std::ops::Range<usize>>,
        text: &str,
        new_selected: Option<std::ops::Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let l = self.doc.cursor().line;
        let Some(line) = self.doc.lines().get(l).cloned() else { return };
        let here = self.doc.cursor().byte;
        let sp = ime_span(&line, range, self.marked_here(), Some(here)).unwrap_or(here..here);
        self.doc.place_char(Pos::new(l, sp.start), false);
        if sp.end > sp.start {
            self.doc.place_char(Pos::new(l, sp.end), true);
        }
        self.doc.compose(text);
        // From where the text actually LANDED: the model snaps the cursor to a
        // grapheme, so a combining mark composed after a letter sits inside
        // the letter's cluster, and a span computed from the requested start
        // took the letter with it on the next update.
        let end = self.doc.cursor().byte;
        let start = end.saturating_sub(text.len());
        self.marked = (!text.is_empty()).then_some((l, start..end));
        // The selection the IME asks for is in UTF-16 units of the TEXT IT
        // JUST GAVE, not of the line: converted through the line, every
        // composition after a non-ASCII letter put the caret in the wrong
        // place.
        if let Some(sel) = new_selected {
            let s = sp.start + utf16_to_byte(text, sel.start);
            self.doc.place_char(Pos::new(l, s), false);
        }
        self.follow_cursor();
        cx.emit(EditorEvent::Changed);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: std::ops::Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // Where the candidate window goes: at the start of the composition, on
        // the cursor's line.
        let row = self.doc.cursor().line.checked_sub(self.scroll_top)?;
        let shaped = self.last_lines.get(row)?;
        let line = self.doc.lines().get(self.doc.cursor().line)?;
        let start = utf16_to_byte(line, range_utf16.start);
        let line_h = px(f32::from(self.scale.line_h()));
        let x =
            bounds.left() + px(self.gutter_w()) - px(self.scroll_x) + shaped.x_for_index(start);
        let y = bounds.top() + line_h * row as f32;
        Some(Bounds::new(point(x, y), size(px(1.0), line_h)))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let p = self.pos_for_point(point);
        let line = self.doc.lines().get(p.line)?;
        Some(byte_to_utf16(line, p.byte))
    }
}

/// What an input method's edit replaces, in bytes of the line: the range it
/// named, else the composition in progress, else `fallback` (or nothing, which
/// leaves the cursor or selection to the model's insert).
fn ime_span(
    line: &str,
    range: Option<std::ops::Range<usize>>,
    marked: Option<std::ops::Range<usize>>,
    fallback: Option<usize>,
) -> Option<std::ops::Range<usize>> {
    match (range, marked) {
        (Some(r), _) => {
            let (a, b) = (r.start.min(r.end), r.start.max(r.end));
            Some(utf16_to_byte(line, a)..utf16_to_byte(line, b))
        }
        (None, Some(m)) => Some(m),
        (None, None) => fallback.map(|b| b..b),
    }
}

fn byte_to_utf16(s: &str, byte: usize) -> usize {
    // On a CHARACTER boundary: a byte inside one sliced as given panics.
    let mut byte = byte.min(s.len());
    while !s.is_char_boundary(byte) {
        byte -= 1;
    }
    s[..byte].chars().map(char::len_utf16).sum()
}

fn utf16_to_byte(s: &str, utf16: usize) -> usize {
    let mut at = 0usize;
    for (i, ch) in s.char_indices() {
        if at >= utf16 {
            return i;
        }
        at += ch.len_utf16();
    }
    s.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The window follows the cursor, and never shows blank below the text.
    #[test]
    fn the_window_follows_the_cursor() {
        // Cursor below the window: the window moves down just far enough.
        assert_eq!(scroll_to_show(0, 5, 4, 20), 2);
        // Cursor above it: up to the cursor.
        assert_eq!(scroll_to_show(10, 3, 4, 20), 3);
        // Already inside: nothing moves.
        assert_eq!(scroll_to_show(4, 5, 4, 20), 4);
        // Never past the last page.
        assert_eq!(scroll_to_show(50, 19, 4, 20), 16);
        // Fewer lines than rows: always the top.
        assert_eq!(scroll_to_show(3, 1, 10, 4), 0);
        // Degenerate rather than panicking.
        assert_eq!(scroll_to_show(3, 1, 0, 4), 0);
    }

    /// Offsets cross between bytes and UTF-16 the way the platform's input
    /// methods count, which is not the way Rust counts.
    #[test]
    fn offsets_cross_both_ways() {
        let s = "aпри";
        assert_eq!(byte_to_utf16(s, 0), 0);
        assert_eq!(byte_to_utf16(s, 1), 1);
        assert_eq!(byte_to_utf16(s, 3), 2, "one Cyrillic letter is 2 bytes, 1 unit");
        assert_eq!(utf16_to_byte(s, 2), 3);
        assert_eq!(utf16_to_byte(s, 99), s.len(), "past the end is the end");
        // And an emoji, which is two UTF-16 units.
        let e = "a🙂b";
        assert_eq!(byte_to_utf16(e, 1), 1);
        assert_eq!(byte_to_utf16(e, 5), 3);
        assert_eq!(utf16_to_byte(e, 3), 5);
    }

    /// A commit with no range replaces the composition; one with a range
    /// replaces that range; and nothing at all leaves the cursor alone.
    #[test]
    fn an_ime_edit_replaces_what_it_should() {
        let line = "при x";
        // Composing "при" (bytes 0..6), then a commit with no range.
        assert_eq!(ime_span(line, None, Some(0..6), None), Some(0..6));
        // A named range is UTF-16 units, and may come reversed.
        #[allow(clippy::reversed_empty_ranges)]
        let reversed = 3..1;
        assert_eq!(ime_span(line, Some(reversed), None, None), Some(2..6));
        assert_eq!(ime_span(line, None, None, Some(4)), Some(4..4));
        assert_eq!(ime_span(line, None, None, None), None);
        // Inside a character is not a place to slice.
        assert_eq!(byte_to_utf16(line, 1), 0);
    }

    /// The box is between three and sixteen lines, whatever is in it.
    #[test]
    fn the_box_has_a_floor_and_a_ceiling() {
        let d = Doc::new("");
        assert_eq!(d.line_count().clamp(MIN_ROWS, MAX_ROWS), MIN_ROWS);
        let many = "x\n".repeat(100);
        assert_eq!(Doc::new(&many).line_count().clamp(MIN_ROWS, MAX_ROWS), MAX_ROWS);
        assert_eq!(Doc::new("a\nb\nc\nd\ne").line_count().clamp(MIN_ROWS, MAX_ROWS), 5);
    }
}
