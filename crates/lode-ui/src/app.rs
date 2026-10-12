//! The workspace view.
//!
//! Layout, left to right: an icon rail, a panel (connections and schema), and
//! the work area. Above the work area a row of result tabs, below it the
//! background-task list and a status strip. That arrangement is dbflux's and is
//! deliberate: the rail changes what the PANEL shows, not what is on the right.
//!
//! The thing this client exists to do, and the previous one did not: **clicking
//! a collection or a table opens a tab and shows its rows.** No statement is
//! typed, and none is invented here — the statement comes from the driver's own
//! `browse` template, which the engine sends in `rpc.hello`.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use std::time::Instant;

use gpui::{
    div, prelude::*, px, size, uniform_list, Bounds, ClipboardItem, Context, Entity, FocusHandle,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Rgba, SharedString,
    TitlebarOptions, WeakEntity,
    Window, WindowBounds, WindowHandle, WindowOptions,
};
use lode_proto::{
    apply_time, cell_text, AuditRow, Dashboard, DriverMeta, Engine, Hello, HistoryRow, Index,
    Message, Node, QueryState, SavedChart, SavedConnection, SavedQuery, TableColumn, Tile, TimeFit,
    TileKind,
    TimeRange,
};
use serde_json::{json, Value};

use crate::export::{self, Format};
use crate::form::ConnectionForm;
use crate::board::{self, Board, DragMode, Pane};
use crate::i18n::Lang;
use crate::input::{InputColors, InputEvent, TextInput};
use crate::metrics::Metrics;
use crate::session::{self, Session, SessionTab};
use crate::theme::{self, Theme};
use crate::widgets::{btn, chip, Btn};
use crate::workspace::{
    bar_label, bar_label_of, clamped_scroll, column_editable, copy_as_insert, copy_as_select, fuzzy_score, row_key,
    value_range, ChartShape, Cond,
    PendingWrite, Toast,
    fmt_duration, needs_confirm_from_error, pick_target, preview, respawn_delay, type_badge, Live,
    ResultView, RunState, SubTab, Tab, Task,
};

gpui::actions!(
    lode,
    [
        /// Down a row, up a row — j and k, and the arrows, because a grid that
        /// only answers to vim keys is a grid half the people cannot drive.
        NextRow,
        PrevRow,
        /// Left and right move between TABS: h and l are the only pair spare,
        /// and moving between results is what this window is for.
        PrevTab,
        NextTab,
        /// The grid sideways. Shift-H and Shift-L, because plain h and l are
        /// already the tabs and taking them would be swapping one unreachable
        /// thing for another.
        ScrollLeft,
        ScrollRight,
        /// Page down and up, ctrl-f and ctrl-b.
        PageDown,
        PageUp,
        /// First and last loaded row.
        FirstRow,
        LastRow,
        /// Open the row under the cursor in the detail panel, or shut it.
        ToggleDetail,
        /// The palette, and the way out of anything.
        TogglePalette,
        Escape,
        /// Run the active tab.
        RunActive,
        /// Move the palette's highlight without leaving the text field.
        PaletteDown,
        PaletteUp,
        PaletteAccept,
        /// A tab of one's own, on the connection in front: ctrl-t.
        NewTab,
        /// Close the tab in front: ctrl-w.
        CloseTab,
        /// The tab you were last in — see `mru_next`. Ctrl-tab, and back again.
        LastTab,
        /// The panel, out of the way and back: ctrl-shift-b (plain ctrl-b is
        /// already a page of rows).
        TogglePanel,
        /// The settings window: ctrl-comma, as everywhere else.
        OpenSettings,
        /// A new connection: ctrl-shift-n.
        NewConnection,
        /// The export row: ctrl-e.
        ToggleExport,
        /// A page of rows forward and back, `[` and `]`.
        PrevPage,
        NextPage,
        /// Straight to a panel: ctrl-shift-a audit, ctrl-shift-t tasks.
        ShowAudit,
        ShowTasks,
        /// Run the active tab again: f5.
        Refresh,
        /// The console's own history, up and down. Its own actions, in its own
        /// key context: `up` in the console is not `up` in the grid.
        ConsolePrev,
        ConsoleNext,
        /// The cell cursor sideways, and what to do with the cell it is on.
        NextCol,
        PrevCol,
        CopyCell,
        CopyRowTsv,
        CopyPageTsv,
        /// Pick a tab by position: ctrl-1 … ctrl-9. Nine, because the tenth
        /// would be ctrl-0 and nobody counts the tenth tab.
        GoTab1,
        GoTab2,
        GoTab3,
        GoTab4,
        GoTab5,
        GoTab6,
        GoTab7,
        GoTab8,
        GoTab9,
    ]
);

/// Bind the window's keys.
///
/// Every one of these is barred inside a text field (`!TextInput`), because a
/// `j` typed into a filter box has to be a `j`. The field's own bindings — the
/// arrows, home, end — stay as they are; these are what is left over when
/// nothing is being typed into.
/// Every key somebody may CHANGE: what it does, its default, and where it
/// works.
///
/// One table, and two things come out of it — the bindings themselves and the
/// Keybindings page. Written by hand before, in two places, with a test to
/// stop them disagreeing; one table cannot disagree with itself.
///
/// The ACTION NAME is the handle an override is stored under, because it is the
/// only stable one: an index into this table would move the first time a row
/// was added in the middle, and a keystroke cannot be its own key when the
/// keystroke is the thing being changed.
macro_rules! keymap {
    ( $( $group:literal, $label:literal, $name:literal, $action:ident, $key:literal, $ctx:expr );* $(;)? ) => {
        /// The table, for the page that shows it.
        pub const KEYMAP: &[(&str, &str, &str, &str)] =
            &[ $( ($group, $label, $name, $key) ),* ];

        /// Bind them, letting an override replace a default.
        fn bind_changeable(
            cx: &mut gpui::App,
            over: &std::collections::BTreeMap<String, String>,
        ) {
            use gpui::KeyBinding;
            let mut out = Vec::new();
            $(
                let want = over.get($name).map(String::as_str).unwrap_or($key);
                // VALIDATED first. `KeyBinding::new` panics on a keystroke it
                // cannot parse, so a session file with one bad line would take
                // the window down on startup — and the window would never get
                // far enough to let anybody fix it.
                let key = if valid_keystroke(want) {
                    want
                } else {
                    eprintln!("lode: {:?} is not a keystroke; {} keeps {:?}", want, $name, $key);
                    $key
                };
                out.push(KeyBinding::new(key, $action, $ctx));
            )*
            cx.bind_keys(out);
        }
    };
}

/// Does gpui's parser accept this keystroke?
///
/// Asked BEFORE binding, because binding an invalid one is a panic. A sequence
/// (`g g`) is several keystrokes, so each part is checked.
pub fn valid_keystroke(s: &str) -> bool {
    let s = s.trim();
    !s.is_empty() && s.split_whitespace().all(|part| gpui::Keystroke::parse(part).is_ok())
}

// Not in a field, and not in the EDITOR: `j`, `k`, `r` and `g` are letters
// somebody types into a statement, and a grid binding that reaches the editor
// makes it impossible to write one.
const OUTSIDE: Option<&str> = Some("Workspace && !TextInput && !Editor");
// These hold a modifier, so they are safe INSIDE a field as well — and have to
// be: ctrl-w while the cursor is in a statement still means close the tab.
const ANYWHERE: Option<&str> = None;

keymap! {
    "THE RESULT", "A row down", "lode::NextRow", NextRow, "j", OUTSIDE;
    "THE RESULT", "A row up", "lode::PrevRow", PrevRow, "k", OUTSIDE;
    "THE RESULT", "First row", "lode::FirstRow", FirstRow, "g", OUTSIDE;
    "THE RESULT", "Last row", "lode::LastRow", LastRow, "shift-g", OUTSIDE;
    "THE RESULT", "A page down", "lode::PageDown", PageDown, "ctrl-f", OUTSIDE;
    "THE RESULT", "A page up", "lode::PageUp", PageUp, "ctrl-b", OUTSIDE;
    "THE RESULT", "The grid left", "lode::ScrollLeft", ScrollLeft, "shift-h", OUTSIDE;
    "THE RESULT", "The grid right", "lode::ScrollRight", ScrollRight, "shift-l", OUTSIDE;
    "THE RESULT", "Show the row", "lode::ToggleDetail", ToggleDetail, "enter", OUTSIDE;
    "THE RESULT", "Run this tab", "lode::RunActive", RunActive, "r", OUTSIDE;
    "THE RESULT", "Run it again", "lode::Refresh", Refresh, "f5", ANYWHERE;
    "THE RESULT", "A cell left", "lode::PrevCol", PrevCol, ",", OUTSIDE;
    "THE RESULT", "A cell right", "lode::NextCol", NextCol, ".", OUTSIDE;
    "THE RESULT", "Copy the cell", "lode::CopyCell", CopyCell, "ctrl-c", OUTSIDE;
    "THE RESULT", "Copy the row", "lode::CopyRowTsv", CopyRowTsv, "ctrl-shift-c", OUTSIDE;
    "THE RESULT", "Copy the loaded rows", "lode::CopyPageTsv", CopyPageTsv, "y", OUTSIDE;
    "THE RESULT", "The next page of rows", "lode::NextPage", NextPage, "]", OUTSIDE;
    "THE RESULT", "The previous page", "lode::PrevPage", PrevPage, "[", OUTSIDE;
    "THE RESULT", "Export", "lode::ToggleExport", ToggleExport, "ctrl-e", ANYWHERE;
    "TABS", "The tab left", "lode::PrevTab", PrevTab, "h", OUTSIDE;
    "TABS", "The tab right", "lode::NextTab", NextTab, "l", OUTSIDE;
    "TABS", "A tab of its own", "lode::NewTab", NewTab, "ctrl-t", ANYWHERE;
    "TABS", "Close it", "lode::CloseTab", CloseTab, "ctrl-w", ANYWHERE;
    "TABS", "The tab before this", "lode::LastTab", LastTab, "ctrl-tab", ANYWHERE;
    "THE WINDOW", "Everything, by name", "lode::TogglePalette", TogglePalette, "ctrl-p", ANYWHERE;
    "THE WINDOW", "Leave what is in front", "lode::Escape", Escape, "escape", ANYWHERE;
    "THE WINDOW", "Settings", "lode::OpenSettings", OpenSettings, "ctrl-,", ANYWHERE;
    "THE WINDOW", "Hide the panel", "lode::TogglePanel", TogglePanel, "ctrl-shift-b", ANYWHERE;
    "THE WINDOW", "New connection", "lode::NewConnection", NewConnection, "ctrl-shift-n", ANYWHERE;
    "THE WINDOW", "Audit", "lode::ShowAudit", ShowAudit, "ctrl-shift-a", ANYWHERE;
    "THE WINDOW", "Tasks", "lode::ShowTasks", ShowTasks, "ctrl-shift-t", ANYWHERE;
}

/// Bind the window's keys.
///
/// Every one of the changeable ones is in `keymap!` above. What is left here is
/// what must NOT be changed: the aliases (the arrows beside `j` and `k`), the
/// keys that only exist inside the palette or the console, and the nine tab
/// positions — nine rows in a table of changeable keys would be nine rows
/// nobody reads to learn one thing.
pub fn bind_workspace_keys(cx: &mut gpui::App) {
    use gpui::KeyBinding;
    // What somebody has changed, read from the session. The same file the
    // window reads a moment later; this is cheap and happens once.
    let over = session::load().keys.unwrap_or_default();
    bind_changeable(cx, &over);
    cx.bind_keys([
        // ALIASES. The arrows do what the letters do, always: a window where
        // the arrow keys do nothing is a window half the people cannot drive,
        // and that is not something to leave to a setting.
        KeyBinding::new("down", NextRow, OUTSIDE),
        KeyBinding::new("up", PrevRow, OUTSIDE),
        // Inside the palette only, where they cannot clash with anything.
        KeyBinding::new("ctrl-n", PaletteDown, Some("Palette")),
        KeyBinding::new("ctrl-j", PaletteDown, Some("Palette")),
        KeyBinding::new("ctrl-k", PaletteUp, Some("Palette")),
        KeyBinding::new("ctrl-y", PaletteAccept, Some("Palette")),
        // And inside the console only.
        KeyBinding::new("up", ConsolePrev, Some("Console")),
        KeyBinding::new("down", ConsoleNext, Some("Console")),
        KeyBinding::new("ctrl-1", GoTab1, ANYWHERE),
        KeyBinding::new("ctrl-2", GoTab2, ANYWHERE),
        KeyBinding::new("ctrl-3", GoTab3, ANYWHERE),
        KeyBinding::new("ctrl-4", GoTab4, ANYWHERE),
        KeyBinding::new("ctrl-5", GoTab5, ANYWHERE),
        KeyBinding::new("ctrl-6", GoTab6, ANYWHERE),
        KeyBinding::new("ctrl-7", GoTab7, ANYWHERE),
        KeyBinding::new("ctrl-8", GoTab8, ANYWHERE),
        KeyBinding::new("ctrl-9", GoTab9, ANYWHERE),
    ]);
}

/// The font to draw in: the first of a short list the text system reports as
/// installed.
///
/// Asked rather than assumed. The literal this replaces was a font that exists
/// on one machine, and on any other the window fell back silently — which looks
/// like a window whose icons are empty boxes for no visible reason. `$LODE_FONT`
/// wins outright, because somebody who sets it has already decided.
fn pick_font(cx: &gpui::App) -> String {
    let installed = cx.text_system().all_font_names();
    let has = |n: &str| installed.iter().any(|f| f == n);
    if let Ok(want) = std::env::var("LODE_FONT") {
        if has(&want) {
            return want;
        }
    }
    // Nerd Fonts first: the interface uses glyphs from the Font Awesome block,
    // and a font without them draws a row of empty boxes.
    for name in [
        "CodeNerdFont",
        "CodeNerdFontMono",
        "Inconsolata LGC Nerd Font Mono",
        "Inconsolata LGC Nerd Font",
        "FiraCode Nerd Font",
        "JetBrainsMono Nerd Font",
        "Hack Nerd Font",
        "DejaVuSansM Nerd Font",
        "Symbols Nerd Font",
        "FiraCode Nerd Font Mono",
    ] {
        if has(name) {
            return name.to_string();
        }
    }
    // Anything with "Nerd" in it, then any monospace-looking name, then
    // whatever the system hands back for an unknown family.
    if let Some(any_nerd) = installed.iter().find(|f| f.contains("Nerd")) {
        return any_nerd.clone();
    }
    for name in ["DejaVu Sans Mono", "Liberation Mono", "monospace"] {
        if has(name) {
            return name.to_string();
        }
    }
    "monospace".to_string()
}

/// Every glyph the interface draws, so each can be checked against the font
/// that was actually chosen.
///
/// Listed rather than discovered, because the check has to happen once at
/// startup: asking the text system per frame would be a font lookup per icon
/// per paint.
/// How many log lines are kept. Enough to hold a whole session's worth of
/// warnings, bounded because a client that runs for a week and talks to a noisy
/// engine would otherwise keep every line of it.
const LOG_KEEP: usize = 500;

/// The size the font is PROBED at, which is not a layout length.
///
/// "Does this family have this glyph" and "how wide is it relative to its size"
/// are both answered at whatever size the question is asked; it is written once
/// here so it does not read as a measurement that forgot to follow the scale.
const GLYPH_PROBE: f32 = 20.0;

const GLYPHS: &[(&str, &str)] = &[
    // The rail.
    ("\u{f1c0}", "DB"),
    ("\u{f233}", "S"),
    ("\u{f1da}", "H"),
    ("\u{f132}", "A"),
    ("\u{f0ae}", "T"),
    ("\u{f013}", "S"),
    // Everything else.
    ("\u{f021}", "~"),
    ("\u{f00c}", "+"),
    ("\u{f00d}", "x"),
    ("\u{f067}", "+"),
    ("\u{f10c}", "o"),
    ("\u{f111}", "*"),
    // A saved chart's row, where a bar chart is the right mark.
    ("\u{f080}", "||"),
    // A collection in the schema tree.
    ("\u{f0c5}", "C"),
    ("\u{f044}", "e"),
    ("\u{f00a}", "#"),
    ("\u{f15c}", "Q"),
    ("\u{f07b}", "/"),
    ("\u{f0ce}", "T"),
    ("\u{f06e}", "V"),
    ("\u{f070}", "-"),
    ("\u{f1f8}", "del"),
    ("\u{f0d7}", "v"),
    ("\u{f0d9}", "<"),
    ("\u{f0da}", ">"),
    ("\u{f0de}", "^"),
    ("\u{f0dd}", "v"),
    // The padlock beside an open connection — see `link_label`.
    (crate::workspace::LINK_LOCKED, "L"),
    (crate::workspace::LINK_OPEN, "U"),
    // The mark a cancelled tab carries — see `workspace::tab_mark`.
    ("\u{f05e}", "/"),
    // The rail's scripts, and the schema-as-a-picture row.
    ("\u{f120}", ">"),
    ("\u{f0e8}", "#"),
    // What a FIELD is, in the tree — see `workspace::field_glyph`. Every one
    // of these is drawn beside a column name, so every one is probed: a mark
    // this font lacks is an empty box in a list of thirteen.
    ("\u{f084}", "K"),
    ("\u{f017}", "t"),
    ("\u{f292}", "#"),
    ("\u{f205}", "b"),
    ("\u{f03a}", "="),
    ("\u{f1b2}", "{"),
    ("\u{f031}", "A"),
];

/// The advance of one character per pixel of text size, in this font.
///
/// `0` rather than `m` or `x`: a digit is the same width as the rest in a
/// monospaced face and close to the average in a proportional one, and the
/// strings being measured here are full of them.
fn char_ratio(cx: &gpui::App, family: &str) -> f32 {
    let font = gpui::Font {
        family: family.to_string().into(),
        features: Default::default(),
        fallbacks: None,
        weight: Default::default(),
        style: Default::default(),
    };
    let id = cx.text_system().resolve_font(&font);
    const REF: f32 = 16.0;
    cx.text_system()
        .advance(id, px(REF), '0')
        .map(|a| f32::from(a.width) / REF)
        // A font that will not measure gets a ratio that errs WIDE, so the
        // comparison errs toward no tooltip rather than toward one on
        // every row.
        .unwrap_or(0.62)
}

/// `AnyElement` from a plain div, so a branch that adds an id and a branch that
/// does not can both be the value of one expression.
fn return_plain(d: gpui::Div) -> gpui::AnyElement {
    d.into_any_element()
}

/// How many documents the tree reads to say what a field holds.
///
/// Small on purpose. A document store declares no column types, so the only
/// source is the documents themselves — and twenty is enough to tell a date from
/// a string while staying a single cheap request. The number is SHOWN beside
/// the count, because a type derived from a sample and a type the server
/// declared are different claims and should not look alike.
const NODE_SAMPLE: usize = 20;

/// Does this family have every glyph the interface draws?
///
/// Measured, not assumed from the name. `typographic_bounds` errors when the
/// glyph is absent, which is exactly the question — and the names are no guide:
/// on this machine not ONE of the six families the picker used to ask for was
/// installed under that name, so it had been falling through to whatever was
/// left, and six of the rail's glyphs were drawing as empty rectangles.
pub(crate) fn covers_all_glyphs(cx: &gpui::App, family: &str) -> bool {
    missing_in(cx, family).is_empty()
}

/// The font the ICONS are drawn in, which is not the font the text is drawn in.
///
/// Two separate jobs. A text font is chosen for reading a result; an icon font
/// is chosen for having the glyphs and drawing them at one width. Nerd Fonts
/// ship a `Mono` variant whose symbols are all one cell wide, and `Symbols Nerd
/// Font Mono` is nothing but those symbols — which is precisely this job.
///
/// Measured against the installed fonts rather than hardcoded, because the
/// hardcoded list is what failed.
fn pick_icon_font(cx: &gpui::App, text_font: &str) -> String {
    if let Ok(want) = std::env::var("LODE_ICON_FONT") {
        if covers_all_glyphs(cx, &want) {
            return want;
        }
    }
    let installed = cx.text_system().all_font_names();
    // Purpose-built symbol fonts first, then any monospaced Nerd variant, then
    // any Nerd font at all, then the text font. First one that COVERS wins.
    let named = |n: &str| installed.iter().any(|f| f == n);
    for name in ["Symbols Nerd Font Mono", "Symbols Nerd Font"] {
        if named(name) && covers_all_glyphs(cx, name) {
            return name.to_string();
        }
    }
    for want_mono in [true, false] {
        for f in installed.iter() {
            if !f.contains("Nerd") {
                continue;
            }
            if want_mono && !f.contains("Mono") {
                continue;
            }
            if covers_all_glyphs(cx, f) {
                return f.clone();
            }
        }
    }
    text_font.to_string()
}

/// Which of those glyphs the given font does NOT have.
///
/// A font without a glyph draws an empty rectangle, and an empty rectangle is
/// read as "that icon is a different size" — which is what was reported. Asking
/// the font is cheap and is the difference between a letter somebody can read
/// and a box that tells them nothing.
///
/// `typographic_bounds` errors when the glyph is absent, which is exactly the
/// question.
fn missing_in(cx: &gpui::App, family: &str) -> std::collections::HashSet<char> {
    let font = gpui::Font {
        family: family.to_string().into(),
        features: Default::default(),
        fallbacks: None,
        weight: Default::default(),
        style: Default::default(),
    };
    let id = cx.text_system().resolve_font(&font);
    let mut missing = std::collections::HashSet::new();
    for (g, _) in GLYPHS {
        if let Some(ch) = g.chars().next() {
            if cx.text_system().typographic_bounds(id, px(GLYPH_PROBE), ch).is_err() {
                missing.insert(ch);
            }
        }
    }
    missing
}

/// Hand a refused save back to the open connection window.
///
/// A free function because the window handle gives back the view itself, and
/// the view's own context is what `save_failed` needs.
fn f_save_failed(form: &mut crate::form::ConnectionForm, why: String, cx: &mut Context<crate::form::ConnectionForm>) {
    form.save_failed(why, cx);
}

/// Print the numbers every panel is laid out from, and what each would hold.
///
/// Because "the panel is empty" is not a number, and three times today a
/// drawing that nobody could look at reached the user broken. The window opens
/// on a workspace tag that is not displayed, so neither end of this
/// conversation has eyes on it — this is the substitute.
pub fn report_panels(cx: &gpui::App) {
    // READ THIS AS "THE DATA IS RIGHT", NOT "THE PANEL IS VISIBLE".
    //
    // It measures what a panel is built FROM — widths, heights, group counts —
    // and it reported all of that correct while the settings panel was drawing
    // nothing at all. It cannot see the layout, so a green line here narrows the
    // search to the drawing; it never closes it.
    println!("NOTE: these are the INPUTS to the layout, not what reached the screen.");
    println!("      Everything here can be right while a panel still draws nothing.");
    let ms = Metrics::default();
    println!("base {} px, icon {} px", ms.base(), ms.icon_size());
    println!("rail      {:>6.0} px wide", ms.rail_w());
    println!("panel_w   {:>6.0} px   <- a panel with no width is a panel with no content", ms.panel_w());
    println!("line_w    {:>6.0} px", ms.line_w());
    println!("outcome_w {:>6.0} px", ms.outcome_w());
    println!("line_h    {:>6.0} px", f32::from(ms.line_h()));
    println!("row_h     {:>6.0} px (grid)", ms.row_h());
    println!("panel_row {:>6.0} px", ms.panel_row_h());
    println!("action    {:>6.0} px in a {:.0} px box", f32::from(ms.action()), ms.action_box());
    // The chrome, which used to be literals chosen against a base of 12.
    println!("status_h  {:>6.0} px   tab_h {:.0}   control_h {:.0}", ms.status_h(), ms.tab_h(), ms.control_h());
    println!("num_w     {:>6.0} px   indent {:.0}   gutter {:.0}   marker {:.0}", ms.num_w(), ms.indent(), ms.gutter(), ms.marker_w());
    println!("palette   {:>6.0} px tall, {:.0} px down", ms.palette_h(), ms.palette_top());
    let (ww, wh) = ms.window(crate::metrics::Window::Settings);
    println!("settings window {ww:.0} x {wh:.0} px");

    // Every number above has to be positive, or the thing it sizes is invisible
    // while still drawing its border — which is exactly what an "empty panel
    // with an edge" looks like.
    let bad: Vec<&str> = [
        ("rail_w", ms.rail_w()),
        ("panel_w", ms.panel_w()),
        ("line_w", ms.line_w()),
        ("outcome_w", ms.outcome_w()),
        ("line_h", f32::from(ms.line_h())),
        ("row_h", ms.row_h()),
        ("panel_row_h", ms.panel_row_h()),
    ]
    .into_iter()
    .filter(|(_, v)| !(*v > 0.0))
    .map(|(n, _)| n)
    .collect();
    if bad.is_empty() {
        println!("geometry: every width and height is positive");
    } else {
        println!("geometry: NOT POSITIVE: {}", bad.join(", "));
    }

    // The settings WINDOW's categories. There is no settings panel any more:
    // the gear opens a window, because a list beside the detail of what is
    // picked in it is not a shape a narrow column can hold.
    //
    // The one marked `*` is the page the window OPENS ON. It is printed
    // because it is the only thing about this window a check from outside can
    // ask: a list with nothing chosen in it looks like a window that failed
    // to load, which is what the old collapsible panel's "none of the groups
    // is open" check was about.
    let cats = crate::settings::Category::all();
    println!(
        "settings categories: {} ({})",
        cats.len(),
        cats.iter()
            .map(|c| {
                let open = if *c == crate::settings::Category::OPENS_ON { "*" } else { "" };
                format!("{}{open}", c.title())
            })
            .collect::<Vec<_>>()
            .join(" · ")
    );

    // Which panels END by returning their own list. Settings once did not: it
    // fell through to the connections path and ended up with two scrolling
    // lists sharing one height.
    println!(
        "panels that return their own list: connections, instance, history, audit, tasks, scripts"
    );
    println!("it cannot see the layout.");
    // `LODE_THEMES` and its five layouts were listed here. They were ways to
    // arrange a theme list inside a NARROW COLUMN, and the column is gone: the
    // list lives in the settings window, where it is simply a list.
    let (dw, dh) = (ms.panel_w(), f32::from(ms.line_h()) * 7.0);
    println!("bottom drawer {dh:.0} px tall; panel {dw:.0} px wide");
    let _ = cx;
}

/// Print which fonts were chosen and whether they carry every glyph.
///
/// The honest form of "the icons look right": the family that was actually
/// resolved, and per glyph its presence and its measured ink box. Equal boxes
/// are the claim, so the boxes are what gets printed.
pub fn report_icons(cx: &gpui::App) {
    let text = pick_font(cx);
    let icons = pick_icon_font(cx, &text);
    println!("text font:  {text}");
    println!("icon font:  {icons}");
    let font = gpui::Font {
        family: icons.clone().into(),
        features: Default::default(),
        fallbacks: None,
        weight: Default::default(),
        style: Default::default(),
    };
    let id = cx.text_system().resolve_font(&font);
    let (mut present, mut widths) = (0usize, Vec::new());
    for (g, fallback) in GLYPHS {
        let ch = g.chars().next().unwrap_or(' ');
        match cx.text_system().typographic_bounds(id, px(GLYPH_PROBE), ch) {
            Ok(b) => {
                present += 1;
                widths.push(cx
                    .text_system()
                    .advance(id, px(GLYPH_PROBE), ch)
                    .map(|a| f32::from(a.width))
                    .unwrap_or(0.0));
                println!(
                    "  U+{:04x}  present  ink {:5.1} x {:5.1}",
                    ch as u32, f32::from(b.size.width), f32::from(b.size.height)
                );
            }
            Err(_) => println!("  U+{:04x}  MISSING  drawn as \"{fallback}\"", ch as u32),
        }
    }
    println!("{present}/{} glyphs present", GLYPHS.len());
    if let (Some(lo), Some(hi)) = (
        widths.iter().cloned().reduce(f32::min),
        widths.iter().cloned().reduce(f32::max),
    ) {
        println!("advance width: {lo:.1} .. {hi:.1} (equal means one cell per icon)");
    }
    let ms = Metrics::default();
    println!(
        "icon {} px, box {} px, rail {} px wide, button {} px tall, gap {} px",
        ms.icon_size(),
        ms.icon_box(),
        ms.rail_w(),
        ms.rail_h(),
        ms.rail_gap()
    );
}

/// One saved tunnel or proxy, as the engine lists it.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ProfileRow {
    pub name: String,
    #[serde(default)]
    pub spec: Value,
}

impl ProfileRow {
    /// What this profile IS, in one line, from its own spec.
    ///
    /// Read off the saved shape rather than stored beside it: a description
    /// written at save time is a second copy that goes stale the first time the
    /// profile is edited.
    pub fn summary(&self) -> String {
        let g = |k: &str| self.spec.get(k).and_then(Value::as_str).unwrap_or("");
        let host = g("host");
        if host.is_empty() {
            return "—".into();
        }
        let user = g("user");
        let port = self.spec.get("port").and_then(Value::as_u64).unwrap_or(22);
        let auth = self
            .spec
            .get("auth")
            .and_then(|a| a.get("kind"))
            .and_then(Value::as_str)
            .or_else(|| self.spec.get("kind").and_then(Value::as_str))
            .unwrap_or("");
        let who = if user.is_empty() { String::new() } else { format!("{user}@") };
        if auth.is_empty() {
            format!("{who}{host}:{port}")
        } else {
            format!("{who}{host}:{port} · {auth}")
        }
    }

    /// The same line, but knowing which KIND of profile it is.
    ///
    /// A proxy has no port 22 and no `user@`. `summary` assumes a tunnel —
    /// which is what it was written for — and a SOCKS proxy on no port at all
    /// came out as `socks-host:22`, a sentence that is simply false. What a
    /// proxy has is a kind (`socks5`, `http`) and a host and port, so that is
    /// what it says.
    pub fn summary_of(&self, kind: &str) -> String {
        if kind != "proxy" {
            return self.summary();
        }
        let g = |k: &str| self.spec.get(k).and_then(Value::as_str).unwrap_or("");
        let host = g("host");
        if host.is_empty() {
            return "—".into();
        }
        let how = match g("kind") {
            "" => "socks5",
            other => other,
        };
        match self.spec.get("port").and_then(Value::as_u64) {
            Some(port) => format!("{how} · {host}:{port}"),
            // No port rather than an invented one: a profile saved without one
            // is a profile that is not finished, and saying `:1080` would hide
            // that behind a plausible number.
            None => format!("{how} · {host} (no port)"),
        }
    }
}

/// What a name is being asked for.
///
/// A saved query used to take the TAB'S TITLE, which is "Draft" for anything
/// typed by hand and the first forty characters of the statement otherwise —
/// so two drafts saved in a row overwrote each other without a word, and
/// nothing in the window ever asked what to call them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameFor {
    Query,
    Chart,
    /// Which folder a saved connection is filed in. An empty answer takes it
    /// out of one, which is why this one accepts an empty name where the other
    /// two refuse it.
    Folder(String),
    /// What to call the script in this tab.
    Script(u64),
}

impl NameFor {
    fn what(&self) -> String {
        match self {
            NameFor::Query => "query".into(),
            NameFor::Chart => "chart".into(),
            NameFor::Folder(conn) => conn.clone(),
            NameFor::Script(_) => "script".into(),
        }
    }
}

/// Every name in a schema tree, at every depth.
///
/// Flattened, because a statement names a table without naming the schema it
/// is in as often as not, and a completion that only offered the top level
/// would offer the one thing nobody types.
fn collect_names(nodes: &[Node], out: &mut Vec<String>) {
    for n in nodes {
        if !out.iter().any(|x| x == &n.name) {
            out.push(n.name.clone());
        }
        collect_names(&n.children, out);
    }
}

/// An export walking the whole result.
struct Exporting {
    tab: u64,
    call_id: u64,
    /// The task's row in the drawer, so progress is visible where every other
    /// long thing reports — and so it can be stopped from there.
    task: u64,
    at: usize,
    writer: crate::export::Streaming,
    total: Option<usize>,
}

/// A page of the bottom drawer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drawer {
    Tasks,
    Log,
    Command,
}

impl Drawer {
    fn key(self) -> &'static str {
        match self {
            Drawer::Tasks => "tasks.title",
            Drawer::Log => "bottom.log",
            Drawer::Command => "console.title",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Drawer::Tasks => "tasks",
            Drawer::Log => "log",
            Drawer::Command => "command",
        }
    }
}

/// One line in the command palette.
pub struct PaletteItem {
    pub label: String,
    pub hint: String,
    pub act: PaletteAct,
}

#[derive(Clone)]
pub enum PaletteAct {
    Rail(Rail),
    View(ResultView),
    GoTab(u64),
    Connect(String),
    Open { conn: String, object: String, schema: Option<String>, kind: String },
    SavedQuery { conn: String, sql: String, name: String },
    HistoryItem { conn: String, sql: String },
    RunActive,
    ToggleExport,
    SaveQuery,
    ToggleConsole,
    NewConnection,
    /// Open a SAVED connection's settings, by name.
    EditConnection(String),
    NewProfile,
    /// Open a saved tunnel's own window, by name.
    EditProfile(String),
    /// A column's width sideways, signed.
    ScrollGrid(f32),
    /// The keystrokes, reachable by name as well — the palette is where a
    /// shortcut is learned.
    NewTab,
    CloseTab,
    LastTab,
    TogglePanel,
    OpenSettings,
    /// A page of rows, signed.
    Page(i64),
    CopyCell,
    CopyRow,
    CopyPage,
}

/// Read a typed cell back into a JSON value.
///
/// `null` is the empty word for "no value", and it has to be typed exactly —
/// otherwise a column holding the TEXT "null" could never be written. The rest
/// follows what the cell held before: a number stays a number, and everything
/// else is text, because guessing that "007" is seven is how a product code
/// becomes an integer.
fn parse_cell(typed: &str, was: Option<&Value>) -> Value {
    if typed == "null" {
        return Value::Null;
    }
    match was {
        Some(Value::Number(_)) => match typed.parse::<i64>() {
            Ok(i) => json!(i),
            Err(_) => match typed.parse::<f64>() {
                Ok(f) => json!(f),
                // It was a number and this is not one. Send the text and let
                // the database refuse it — which it will, clearly, in its own
                // words, rather than this silently storing a zero.
                Err(_) => json!(typed),
            },
        },
        Some(Value::Bool(_)) => match typed {
            "true" => json!(true),
            "false" => json!(false),
            other => json!(other),
        },
        _ => json!(typed),
    }
}

/// Rows fetched per page.
const PAGE: usize = 200;

/// Grid metrics. A data grid wants DENSITY — the complaint about the first
/// version was that there was more air than data in it. 20px a row with 6px of
/// side padding fits a third again as many rows on a screen and still leaves a
/// line of space between them; 150px is a column that shows a short value whole
/// without wasting half a screen on an id.
// Was `const ROW_H: f32 = 20.0; const COL_W: f32 = 150.0;`. Both now come from
// the type scale: a row that does not grow with the text in it pinches, and the
// pinch is invisible in a screenshot taken at the old size. See `metrics.rs`.
//
// The row-number column went the same way (`metrics::num_w`). It was 44 and it
// takes part in the grid's total width, so at a large text size the numbers
// overflowed a column the arithmetic still believed was 44 wide — and the last
// data column became unreachable by exactly the difference.
const BLOCKING: Duration = Duration::from_secs(15);

/// What the icon rail selects. It changes the PANEL, never the work area.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Rail {
    Connections,
    /// What the server on the other end is doing. Reading this COSTS the server
    /// a round trip, which is why it is its own panel: it happens when it is
    /// being looked at and not otherwise.
    Instance,
    /// Every statement this engine has run, from either client — the history is
    /// the ENGINE's, so the editor's runs are in here too.
    History,
    /// What CHANGED, and what was stopped from changing. Different panel from
    /// History on purpose: history is every statement, most of them reads, and
    /// a refusal buried in a thousand SELECTs is a refusal nobody finds.
    Audit,
    Tasks,
    /// The person's own code, saved: the connection's and the global ones.
    ///
    /// A panel rather than a tab list, because a script is opened the way a
    /// saved query is — picked from a list and opened in a tab of its own.
    Scripts,
    // There is no `Settings` here any more. The gear at the bottom of the rail
    // opens a WINDOW: almost everything that belongs in settings is a list
    // beside the detail of what is picked in it — tunnels, proxies, hooks,
    // drivers, MCP policies — and a narrow column cannot hold that shape.
}

impl Rail {
    fn glyph(self) -> &'static str {
        match self {
            // Font Awesome codepoints, carried by every Nerd Font patch.
            Rail::Connections => "\u{f1c0}",
            // A SERVER, not a bar chart. The panel is about the machine on
            // the other end — who is connected to it, what it is running —
            // and a chart is what one of its pages happens to show.
            Rail::Instance => "\u{f233}",
            Rail::History => "\u{f1da}",
            Rail::Audit => "\u{f132}",
            Rail::Tasks => "\u{f0ae}",
            // A terminal: a script is a program, not a document.
            Rail::Scripts => "\u{f120}",
        }
    }
    /// The key its name is under. Not the name itself: a `&'static str` here
    /// would be the English one, and this is read in whatever language the
    /// window is drawn in.
    fn key(self) -> &'static str {
        match self {
            Rail::Connections => "rail.connections",
            Rail::Instance => "rail.instance",
            Rail::History => "rail.history",
            Rail::Audit => "rail.audit",
            Rail::Tasks => "rail.tasks",
            Rail::Scripts => "rail.scripts",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Rail::Connections => "Connections",
            Rail::Instance => "Instance",
            Rail::History => "History",
            Rail::Audit => "Audit",
            Rail::Tasks => "Tasks",
            Rail::Scripts => "Scripts",
        }
    }
}

/// A run of several statements out of one editor.
///
/// Kept whole rather than as a queue of asks, because the run has to be able to
/// STOP: statement three usually depends on statement two, and a queue already
/// handed to the engine cannot be called back.
pub struct Multi {
    /// The tab the text came from — where the card is drawn.
    pub tab: u64,
    pub conn: String,
    /// What the tab is called, which each step's title is built from.
    pub title: String,
    pub stmts: Vec<String>,
    /// How many have been started.
    pub at: usize,
    /// Which tab the step in flight is in, so its ending can be recognised.
    pub waiting: Option<u64>,
    /// Whether a person has said yes.
    pub asked: bool,
}

/// A schema change being filled in — see `Workspace.ddl`.
#[derive(Clone)]
struct DdlForm {
    conn: String,
    table: String,
    schema: Option<String>,
    /// The column the menu was opened on, for the title.
    column: String,
    op: String,
    label: String,
    asks: Vec<lode_proto::DdlAsk>,
    /// One per ask; meaningful only where the ask is a flag.
    flags: Vec<bool>,
    /// A REPEATING GROUP's rows, by the index of the ask that declared it:
    /// for each row, one flag per flag the row asks for. How many rows there
    /// are is the length of this; what is typed in them lives in `inputs`,
    /// under `ddl-{ask}-{row}-{field}`, like every other box here.
    rows: std::collections::BTreeMap<usize, Vec<Vec<bool>>>,
}

/// What an outstanding request was for.
enum Pending {
    /// `schema.ddl` asked for by the context menu: the answer goes on the
    /// clipboard rather than into a tab.
    DdlCopy,
    /// One page of an export walking the whole result.
    ExportPage,
    /// What the settings window's Access and MCP pages report.
    AccessList,
    Approvals,
    /// An answer given; the queue is asked for again.
    ApprovalDecided,
    /// A sign-in the engine was asked to resolve, and one it was asked to
    /// store as a profile.
    AccessTest { profile: String },
    AccessImport { profile: String },
    /// An older client's database, read in.
    StoreImport,
    /// The saved scripts, for the names a hook can point at.
    ScriptNames,
    /// How many statements the box holds, asked before running it.
    Split { tab: u64 },
    /// One table's columns, for the diagram that is being drawn.
    DiagramColumns { tab: u64, table: String, schema: Option<String> },
    /// One of the driver's live views.
    Inspect { name: String },
    /// A row of one, asked about and then acted on.
    InstanceAct { name: String, key: String, confirm: bool },
    /// A script started: the answer carries the `run_id` its output arrives
    /// under.
    ScriptRun { tab: u64 },
    /// A script stored under a name.
    ScriptSaved { tab: u64, name: String },
    StoreStatus,
    Connections,
    Connect { name: String, driver: String },
    Disconnect { name: String },
    Structure { name: String },
    Execute { tab: u64, task: u64 },
    Page { tab: u64 },
    Ignore(&'static str),
    /// A console line, waiting to hear whether it destroys something.
    Classify { conn: String, statement: String },
    /// One `conn.test` stage asked from the connection window.
    FormTest { stage: &'static str, form: WeakEntity<ConnectionForm> },
    /// A secret the connection window asked to be moved into the wallet. The
    /// field is only switched over once the engine says it LANDED: switching
    /// first and failing after would lose the password that was typed.
    VaultPut { field: String, name: String, form: WeakEntity<ConnectionForm> },
    /// THE WALLET. Three things are asked of it and each answer goes
    /// somewhere different, which is why they are three variants rather than
    /// one with a tag.
    ///
    /// An unlock asked FOR A FORM carries the form that asked, because the
    /// point of it is the secret that form is about to read — and `field`
    /// says which one, when the unlock was for a particular box rather than
    /// for the window as a whole.
    WalletForForm { field: Option<String>, form: WeakEntity<ConnectionForm> },
    /// What `vault.status` answered: reachable, exists, locked.
    WalletStatus,
    /// Something was DONE to it — unlocked, made, locked — and the word is
    /// carried so the page can say which.
    WalletDid { what: &'static str },
    /// The saved tunnel or proxy profiles, by kind.
    Profiles { kind: &'static str },
    /// The AWS profile names the engine found in `~/.aws/config`.
    AwsProfiles,
    /// A profile was stored; the list is asked for again.
    ProfileSaved { kind: &'static str },
    /// Which connections point at one profile, asked before touching it.
    ProfileUsers { name: String },
    /// A tree node's fields and indexes, asked when it was expanded.
    NodeColumns { key: String },
    NodeIndexes { key: String },
    /// The small sample a document store needs before it can say what a field
    /// holds. Two steps, because a result is run and then paged.
    NodeSample { key: String },
    NodeSamplePage { key: String, call_id: u64 },
    /// How many saved queries a connection has, asked BEFORE it is removed so
    /// the question can say what would be lost.
    ConnQueryCount { name: String },
    ConnRemoved { name: String },
    /// A profile was removed, and the engine says which connections used it.
    ProfileRemoved { kind: &'static str, name: String },
    /// A tab's statement was sent to be classified before it is run.
    ClassifyTab { tab: u64, statement: String },
    /// The engine was asked to rename a connection; the edited spec follows
    /// once it answers, so a refused rename never reaches the store as a save.
    Rename { to: String, driver: String, spec: Value },
    /// A connection saved from that window. `rename_from` is the name it used
    /// to have: the removal of the old one waits for this save to SUCCEED,
    /// because sending both at once loses the connection entirely when the
    /// save is refused (a name already taken, a store that would not write).
    FormSave { rename_from: Option<String> },
    History,
    Audit,
    Metrics { conn: String },
    SavedQueries { conn: String },
    SavedCharts { conn: String },
    /// The dashboards on one connection, by name.
    Dashboards { conn: String },
    /// One board's layout, on its way into a tab.
    Board { tab: u64 },
    /// The saved charts a board needs to find the statements behind its names.
    BoardCharts { tab: u64 },
    /// One tile's statement, launched. `tile` is the index into the board's
    /// tiles — a board is drawn from that list in that order, and the index is
    /// what connects a running call back to the square it belongs to.
    BoardRun { tab: u64, tile: usize },
    BoardPage { tab: u64, tile: usize },
    BoardSaved { tab: u64 },
    /// The columns of a tab's object — where the identifying key comes from.
    Columns { tab: u64 },
    Indexes { tab: u64 },
    Ddl { tab: u64 },
    /// A write the engine has been asked to DESCRIBE, not to do.
    RowPlan {
        tab: u64,
        row: usize,
        key: Vec<(String, Value)>,
        set: Vec<(String, Value)>,
        delete: bool,
        insert: bool,
    },
    /// The same write, confirmed.
    RowApply { tab: u64 },
}

pub struct Workspace {
    theme: Theme,
    theme_name: String,

    engine: Option<Engine>,
    hello: Option<Hello>,
    fatal: Option<String>,
    /// How many times the engine has been started again after it exited, and
    /// when the next attempt is due. See [`respawn_delay`].
    /// Keys somebody has changed: action name → keystroke. Applied at startup
    /// by `bind_workspace_keys`; changing one here rebinds it at once.
    key_over: std::collections::BTreeMap<String, String>,
    /// Folders folded away, by key. Remembered, like the panel itself.
    shut_groups: std::collections::BTreeSet<String>,
    /// Something asked for the keyboard back, from a place that had no
    /// `Window` to give it. Acted on by `pump`, which has one.
    focus_back: bool,
    /// The context menu, while one is open — see `menu.rs`.
    menu: Option<crate::menu::Open>,
    /// Which tabs were visited, most recent first — see `mru_next`. Ctrl-tab
    /// goes along this rather than along the strip, so pressing it twice comes
    /// back to where it started.
    mru: Vec<u64>,
    /// The panel, folded away. Remembered, because somebody who wants the room
    /// wants it next time too.
    panel_hidden: bool,
    /// An export writing the WHOLE result, page by page.
    ///
    /// The tab it is reading, the file being written, and the next offset to
    /// ask for. Held here rather than in the tab because it outlives what the
    /// tab shows: the grid goes on holding one page while this walks the rest.
    exporting: Option<Exporting>,
    /// A connection somebody asked to close while it was still working, and
    /// what it is working on.
    confirm_disconnect: Option<(String, Vec<String>)>,
    /// Whether a secret may be stored ONLY as a reference to somewhere else
    /// — the wallet, the environment, a file — and never as the thing
    /// itself. Off by default, because a client that refuses to hold a
    /// password before anybody has a wallet is a client nobody can connect
    /// with; on, it is the stronger rule and the connection window stops
    /// offering to keep one.
    secrets_from_a_source: bool,
    /// What the wallet last said, for the Keyring page.
    wallet: crate::settings::Wallet,
    /// The last thing that happened to the wallet, in words, for the page
    /// that shows it. `None` once it has been read: it is news, not state.
    wallet_said: Option<String>,
    /// Which WAY the open document is being edited: field by field, or the
    /// whole of it as JSON. One flag rather than one per document, because
    /// `editing_doc` already says only one is open at a time.
    doc_whole: bool,
    /// Set when the whole-row card has just opened and has not been handed
    /// the keyboard yet — see `cell_focus`.
    doc_focus: bool,
    /// The whole-document editor, when that is the way being used.
    doc_editor: Option<(u64, Entity<crate::editor_el::Editor>)>,
    /// Set when a cell card has just opened and the keyboard has not been
    /// handed to it yet.
    ///
    /// The focusing itself happens in `render`, because that is where there
    /// is a `Window` — `begin_edit` is reached from a menu action and from
    /// two click handlers that have dropped theirs, and threading one down
    /// three paths to call a single method is more moving parts than a flag
    /// the next frame clears.
    cell_focus: bool,
    /// The cell being edited, and the editor holding its value. One at a
    /// time, because `Tab.editing` is one at a time.
    cell_editor: Option<(u64, Entity<crate::editor_el::Editor>)>,
    /// A schema change being filled in.
    ///
    /// What it asks for is not decided here: the driver's `DdlOp` says which
    /// holes its template has and what kind of thing goes in each, and this
    /// holds one answer per hole. A driver that gains an operation gains a
    /// form for it without a line changing in this file.
    ddl: Option<DdlForm>,
    /// How far back in the console's history the prompt is showing, if at all.
    console_hist: Option<usize>,
    /// A connection somebody has asked to remove, and what would go with it:
    /// `(name, saved queries)`. The count is `None` until the engine answers.
    confirm_conn_rm: Option<(String, Option<usize>)>,
    /// A save is waiting for a name — see `NameFor`.
    naming: Option<NameFor>,
    save_name: Entity<TextInput>,
    /// Something changed that belongs in the session file, and it has not been
    /// written yet. See `remember`.
    session_dirty: bool,
    /// When it was last written, so a burst of changes costs one write.
    session_written: Option<Instant>,
    /// Warnings and errors nobody has looked at yet. The log used to be
    /// write-only — twenty places pushed into it and no screen ever read it,
    /// so a plaintext warning or a refused classify went nowhere. This is the
    /// number beside the task count, and opening Tasks clears it.
    log_unread: usize,
    respawn_attempts: u32,
    respawn_at: Option<std::time::Instant>,
    store_ok: bool,
    /// Where the engine's own database is, as it answered — shown on the
    /// settings window's About page, because "where is my saved connection"
    /// has no answer anywhere else.
    store_path: String,
    /// What the engine found for `access.list`, cached for the settings window.
    /// Asked when that window opens: it costs a round trip and is not wanted
    /// until somebody looks.
    access: Vec<Value>,
    /// The saved scripts' names, for a hook that points at one by name.
    script_names: Vec<String>,
    /// The saved scripts themselves, for the panel that lists them: the
    /// connection's and the global ones, as the engine returned them.
    scripts: Vec<Value>,
    /// A multi-statement run: what is in the box, and how far it has got.
    multi: Option<Multi>,
    /// A step that finished, noticed in a notification and acted on in `pump`.
    multi_advance: Option<(u64, bool)>,
    /// Whether the icon font was picked by hand rather than derived from the
    /// text font. A derived one follows the text font; a chosen one does not.
    icon_font_chosen: bool,
    /// A font that was asked for and is NOT installed, so the page can say
    /// what was used instead. `None` when what was asked for is what was got.
    font_asked: Option<String>,
    icon_asked: Option<String>,
    /// Something changed that the settings window shows. Pushed from `pump`:
    /// see `poke_settings`.
    settings_dirty: bool,
    /// Which live view is open, by the name the driver gave it.
    inspecting: Option<String>,
    /// What that view answered: its columns and its rows.
    inspected: Option<(Vec<lode_proto::Column>, Vec<Vec<Value>>)>,
    /// Which of those rows the action applies to, by key, where the driver
    /// narrowed it. `None` means every row.
    inspect_acts: Option<Vec<String>>,
    inspect_error: Option<String>,
    /// A row the engine has described and a person has not yet agreed to:
    /// `(view, key, what the engine said it would do)`.
    act_confirm: Option<(String, String, String)>,
    /// Which point of which tab's chart the pointer is over.
    ///
    /// On the workspace rather than worked out while painting, because a paint
    /// closure cannot read the entity it is painting for — the same rule that
    /// keeps a child window from reading this one.
    chart_hover: Option<(u64, usize)>,
    /// Where the plot area is and how wide: a mouse event carries a window
    /// coordinate, and the nearest point needs one relative to the plot.
    chart_bounds: Option<(f32, f32)>,
    /// Which tab a running script's output belongs to, by the engine's run id.
    script_runs: HashMap<u64, u64>,
    /// Whether the remembered script tabs have been reopened. Once, and not on
    /// a connection: see `reopen_scripts`.
    scripts_reopened: bool,
    /// The MCP approval queue — what an agent has asked a PERSON to allow.
    ///
    /// Kept in the window rather than only in the settings page, because it is
    /// not a setting: something is waiting for an answer, and a queue nobody
    /// is told about is a queue that never empties. The status line counts it.
    approvals: Vec<Value>,
    /// When the queue was last asked for, so the poll is a poll and not a race
    /// with the frame rate.
    approvals_at: Option<Instant>,

    saved: Vec<SavedConnection>,
    conns: Vec<Live>,
    /// Which schema branches are open, keyed by connection + path.
    open_nodes: HashSet<String>,
    /// A table's or collection's fields and indexes, by the node's key.
    ///
    /// Asked when the node is EXPANDED, not when the connection opens: he has
    /// thirty-nine collections, and asking for both up front would be
    /// seventy-eight requests before anything is looked at.
    node_fields: HashMap<String, Vec<TableColumn>>,
    node_indexes: HashMap<String, Vec<Index>>,
    /// Keys already asked for, so re-opening a node does not ask again.
    node_asked: HashSet<String>,
    /// A small sample of documents per node, for drivers that declare no column
    /// types — which is every document store. The derived type is SAID to be
    /// derived; see `NODE_SAMPLE`.
    node_sample: HashMap<String, Vec<Vec<Value>>>,
    /// The column order of that sample, so a value can be matched to a field.
    node_sample_cols: HashMap<String, Vec<String>>,
    /// A sample's call, by id, while it runs: `call_id -> node key`. A sample is
    /// the one call that belongs to NEITHER a tab nor a board tile, so without
    /// this its `query.state` has nowhere to land.
    sample_calls: HashMap<u64, String>,

    tabs: Vec<Tab>,
    active: usize,
    next_tab: u64,
    /// Where the tab strip is scrolled to. Held here so the strip can be
    /// MOVED — opening the twentieth tab has to bring it into view, and
    /// nothing else can scroll an element it does not have the handle to.
    tab_scroll: gpui::ScrollHandle,
    /// Which tab the strip was last scrolled to follow. The strip follows the
    /// chosen tab when the CHOICE changes, and only then: following on every
    /// frame would drag the strip back every time somebody scrolled it by hand
    /// to look at a neighbour.
    tab_shown: std::cell::Cell<Option<usize>>,

    pending: HashMap<u64, Pending>,
    /// call_id → tab id.
    calls: HashMap<u64, u64>,
    /// A dashboard tile's running call: call_id to (tab, tile). Separate from
    /// `calls` because a board tile is not the tab's one result — a board has
    /// as many results at once as it has charts.
    board_calls: HashMap<u64, (u64, usize)>,
    /// Words to put in the tile box on the next pump.
    ///
    /// Set from `board_drag_start`, which is a mouse-down handler already
    /// borrowing the workspace and has no `Context` to update an entity with.
    pending_tile_text: Option<String>,
    /// Which TAB has a tile being dragged, tracked at the root like a column
    /// resize: the pointer leaves the tile's own square long before the drag is
    /// over. What is being dragged, and how, is on the board's own `Drag`.
    dragging: Option<u64>,
    /// How wide the canvas was last time it was drawn.
    ///
    /// DERIVED from the viewport rather than measured: GPUI lays out after the
    /// element tree is built, so the width a drag needs is not available while
    /// the drag handler is being written. Derived is enough because the drag
    /// only needs it to decide WHICH CELL the pointer is over, and the layout
    /// it is derived from is the one this file also writes.
    canvas_w: f32,
    /// call_id → task id, so a finished call closes its task.
    call_tasks: HashMap<u64, u64>,

    tasks: Vec<Task>,
    next_task: u64,
    /// Which page of the bottom drawer is open, if any.
    ///
    /// ONE strip instead of three. The console had its own bar with its own
    /// heading, the tasks had another, and the status line a third — so between
    /// a quarter and a third of the window's height was chrome saying what it
    /// was rather than showing anything, and all three were there whether they
    /// held anything or not.
    drawer: Option<Drawer>,

    rail: Rail,
    status: String,
    log: std::collections::VecDeque<(String, String)>,

    /// What was open last time, held until its connections come back: a tab can
    /// only be reopened once its connection has a schema again, which is several
    /// round trips after start.
    restore: Session,

    /// The sidebar's filter box.
    filter: Entity<TextInput>,
    /// Every field of every tab's query bar, keyed by (tab, field).
    ///
    /// The empty key USED to be the statement box. It is now a multi-line
    /// editor, which is a different entity — see `editors`.
    inputs: HashMap<(u64, String), Entity<TextInput>>,
    /// The statement editor of each tab that has one: a driver with a QUERY
    /// FORM gets fields instead, because what it wants is a filter and a limit
    /// rather than a language.
    editors: HashMap<u64, Entity<crate::editor_el::Editor>>,

    /// The console: a line typed straight at a connection.
    console: Entity<TextInput>,
    history: Vec<HistoryRow>,
    /// The history panel's own search box.
    history_filter: Entity<TextInput>,
    /// The engine's audit log, and how much of a statement it is keeping.
    ///
    /// `audit_mode` is shown to the reader: a blank statement column with no
    /// explanation reads as a broken client, and it is a setting on the engine.
    audit: Vec<AuditRow>,
    audit_mode: String,
    audit_filter: Entity<TextInput>,
    /// The three boxes of a board's shared time range. One set, not one per
    /// board: only one board is being looked at at a time, and three boxes per
    /// open tab would be three boxes nobody can see.
    /// The board's name, and the selected tile's words.
    board_name: Entity<TextInput>,
    tile_text: Entity<TextInput>,
    board_time_col: Entity<TextInput>,
    board_time_from: Entity<TextInput>,
    board_time_to: Entity<TextInput>,
    /// The type scale. One number; every size in the window comes off it.
    scale: Metrics,
    /// Which row's full reason is open. One at a time: a refusal's reason is a
    /// sentence, and a list where every row is three lines tall is a list
    /// nobody scans.
    audit_open: Option<i64>,

    /// What the server last said about itself, and which connection said it.
    metrics: Vec<lode_proto::Metric>,
    metrics_conn: Option<String>,
    metrics_error: Option<String>,
    /// How often to ask again, or None for "only when asked".
    ///
    /// None by DEFAULT. Repeating a statistics query against somebody's
    /// production database is a decision for the person looking at it, and a
    /// window that starts a timer on its own has made that decision for them.
    metrics_every: Option<Duration>,
    metrics_at: Option<Instant>,
    metrics_inflight: bool,

    /// The command palette, while it is open.
    palette_open: bool,
    palette_input: Entity<TextInput>,
    palette_sel: usize,

    /// Short-lived corner messages. Never the only place an error appears.
    toasts: Vec<Toast>,
    next_toast: u64,

    /// A column being dragged wider: (tab, column, where the drag began, the
    /// width it had then).
    resizing: Option<(u64, usize, f32, f32)>,
    /// Dragging the panel's edge: where the pointer started and how wide the
    /// panel was then.
    panel_drag: Option<(f32, f32)>,

    /// Where the result grid is scrolled to, sideways.
    grid_scroll: gpui::ScrollHandle,
    /// The row list's own handle, so moving the cursor with the keyboard can
    /// bring the row into view. Without it `j` thirty times moved a selection
    /// nobody could see: the highlight was real and thirty rows below the fold.
    grid_rows: gpui::UniformListScrollHandle,
    /// How much wider than the window the grid is, in pixels.
    ///
    /// DERIVED from the column widths rather than read from the scroll handle.
    /// `ScrollHandle::max_offset` is filled during PAINT, so the first render
    /// reads zero — and since nothing redraws afterwards, the scrollbar never
    /// appeared and the first keypress clamped the scroll to nothing. A `Cell`
    /// because `table_el` takes `&self`, and the alternative is threading a
    /// width back out of a render function.
    grid_overflow: std::cell::Cell<f32>,
    /// How far the TAB STRIP can be scrolled, measured on the frame that was
    /// painted. Kept for the same reason as `grid_overflow`: the arrows and
    /// the wheel both need to know whether there is anything past the edge,
    /// and that is a fact about the layout, not about the tabs.
    tab_overflow: std::cell::Cell<f32>,
    /// The tree view's scroller and the JSON view's, so each can be given a
    /// VISIBLE bar — gpui draws none, and a view that scrolls without saying
    /// so is a view whose records past the fold look like records that are not
    /// there.
    tree_scroll: gpui::ScrollHandle,
    json_scroll: gpui::ScrollHandle,
    /// Whether a vertical bar is being dragged. One flag, because one bar is
    /// under the pointer at a time.
    vbar_drag: std::cell::Cell<bool>,
    /// Whether the horizontal bar is being dragged right now.
    ///
    /// A drawn bar that cannot be grabbed is decoration, and decoration that
    /// looks like a control is worse than no control: somebody tries it, it
    /// does nothing, and they conclude the grid does not scroll.
    hbar_drag: std::cell::Cell<bool>,
    /// The language the chrome is drawn in. The ENGINE is not translated —
    /// its refusals and its audit log are the record, and a record whose
    /// meaning depends on who ran it cannot be read by anybody else.
    lang: Lang,
    /// How many spaces the JSON view indents by. Two, three or four: the
    /// argument about which is right is older than this program, so it is a
    /// setting rather than a decision.
    json_indent: u8,
    /// The AWS profile names out of `~/.aws/config`, for a parameter that a
    /// driver declares as `ParamType::AwsProfile`.
    aws_profiles: Vec<String>,
    /// The open tunnel window, if there is one.
    profile_window: Option<gpui::WindowHandle<crate::profile::ProfileForm>>,
    /// The settings window. A WINDOW, because almost everything in settings is
    /// a list beside the detail of what is picked in it, and a panel is a
    /// column.
    settings_window: Option<gpui::WindowHandle<crate::settings::SettingsWindow>>,
    /// A profile somebody has pressed delete on, waiting to be confirmed.
    /// Which connections point at each profile, by profile name. Asked before
    /// anything is removed, which is what makes it a warning.
    profile_users: std::collections::BTreeMap<String, Vec<String>>,
    /// The saved tunnel and proxy profiles, by kind.
    ///
    /// A bastion is one machine and twenty connections go through it. The engine
    /// has had profiles since protocol 9 and no client has ever shown them, so
    /// the feature existed and was unreachable.
    profiles: std::collections::BTreeMap<&'static str, Vec<ProfileRow>>,
    /// How wide one character is, per pixel of text size.
    ///
    /// Measured once at startup from the font actually resolved, so "does this
    /// line fit" is arithmetic rather than a guess. The text font here is
    /// monospaced, which makes it exact; for a proportional one it is an
    /// average, and the comparison is deliberately biased so that a tooltip is
    /// MISSED rather than shown on a line that was never cut — a tip on every
    /// row is noise, and noise is worse than a gap.
    char_ratio: f32,
    /// The glyphs the ICON font does not have, worked out once at startup.
    missing_glyphs: std::collections::HashSet<char>,
    /// The font the icons are drawn in — not the font the text is drawn in.
    icon_family: String,
    /// The font family the window is actually drawing in.
    ///
    /// Was the literal `"CodeNerdFont"`, which is a font on ONE machine. It is
    /// now the first of a short list that the text system reports as installed,
    /// and the Settings panel says which one won — a window that silently fell
    /// back to a default is a window whose icons are empty boxes for a reason
    /// nobody can see.
    font_family: String,
    /// Every theme file found, by name. Read at start and on demand, because a
    /// theme installed while the window is open should be findable without
    /// restarting it.
    themes: std::collections::BTreeMap<String, std::path::PathBuf>,
    /// The window's own focus, so the vim keys know whether a field has it.
    focus: FocusHandle,
    /// The export row, while it is open, and where it would write.
    export_open: bool,
    export_format: Format,
    export_path: Entity<TextInput>,
    /// The connection window, while one is open. A WINDOW, not a layer: the
    /// window manager owns it like any other.
    form_window: Option<WindowHandle<ConnectionForm>>,
    /// A statement the ENGINE called destructive, held with its reason until
    /// someone says yes. Nothing runs from here without that.
    confirm: Option<(String, String, String)>,
}

impl Workspace {
    pub fn new(cx: &mut Context<Self>) -> Self {
        // Read ONCE, and FIRST: the theme, the type scale and the window's
        // fields all come out of it.
        let restore = session::load();
        // WHAT WAS ASKED FOR, and what was available. A name from the session
        // or `$LODE_FONT` that is not installed falls back — and the fallback
        // is recorded so the settings page can SAY it fell back, rather than
        // showing a font nobody chose as though they had.
        let installed = cx.text_system().all_font_names();
        let asked = restore
            .font
            .clone()
            .or_else(|| std::env::var("LODE_FONT").ok())
            .filter(|n| !n.is_empty());
        let font_family = match asked.as_ref().filter(|n| installed.contains(n)) {
            Some(n) => n.clone(),
            None => pick_font(cx),
        };
        let font_asked = asked.filter(|n| *n != font_family);
        let icon_asked = restore
            .icon_font
            .clone()
            .or_else(|| std::env::var("LODE_ICON_FONT").ok())
            .filter(|n| !n.is_empty());
        let icon_family = match icon_asked.as_ref().filter(|n| installed.contains(n)) {
            Some(n) => n.clone(),
            None => pick_icon_font(cx, &font_family),
        };
        let icon_asked = icon_asked.filter(|n| *n != icon_family);
        // The session's theme before anything else. It was being saved and
        // never read, so the choice survived to the file and no further.
        let (theme_name, theme) = theme::pick_named(restore.theme.as_deref());
        let colors = input_colors(&theme);
        // The LANGUAGE before the fields: a placeholder is a word somebody
        // reads, so it comes out of the catalogue like every other one.
        let lang = restore
            .lang
            .as_deref()
            .and_then(Lang::from_tag)
            .or_else(Lang::from_env)
            .unwrap_or_default();
        let filter =
            cx.new(|cx| TextInput::new(cx, lang.tr("ph.filter_conns"), colors));
        cx.subscribe(&filter, |_this, _input, _ev: &InputEvent, cx| {
            // Typed into the filter: the panel is rebuilt from it each frame,
            // so there is nothing to do but ask for that frame.
            cx.notify();
        })
        .detach();
        let export_path = cx.new(|cx| TextInput::new(cx, "result.csv", colors));
        let history_filter = cx.new(|cx| TextInput::new(cx, lang.tr("ph.search_history"), colors));
        let audit_filter = cx.new(|cx| TextInput::new(cx, lang.tr("ph.search_audit"), colors));
        let board_name = cx.new(|cx| TextInput::new(cx, lang.tr("ph.name_dashboard"), colors));
        let tile_text = cx.new(|cx| TextInput::new(cx, lang.tr("ph.tile_heading"), colors));
        let board_time_col = cx.new(|cx| TextInput::new(cx, lang.tr("ph.column"), colors));
        let board_time_from = cx.new(|cx| TextInput::new(cx, "2026-01-01", colors));
        let board_time_to = cx.new(|cx| TextInput::new(cx, "2026-02-01", colors));
        let palette_input = cx.new(|cx| TextInput::new(cx, lang.tr("ph.find_command"), colors));
        let save_name = cx.new(|cx| TextInput::new(cx, lang.tr("ph.name_enter"), colors));
        cx.subscribe(&save_name, |this, input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Submit) {
                let name = input.read(cx).text().trim().to_string();
                this.named(name, cx);
            }
            cx.notify();
        })
        .detach();
        let console = cx.new(|cx| {
            TextInput::new(cx, lang.tr("ph.console"), colors)
        });
        cx.subscribe(&console, |this, input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Submit) {
                let line = input.read(cx).text().trim().to_string();
                if !line.is_empty() {
                    this.console_hist = None;
                    this.console_submit(line, cx);
                }
            }
            cx.notify();
        })
        .detach();
        let mut w = Workspace {
            theme,
            theme_name,
            engine: None,
            hello: None,
            fatal: None,
            exporting: None,
            confirm_disconnect: None,
            ddl: None,
            console_hist: None,
            key_over: restore.keys.clone().unwrap_or_default(),
            secrets_from_a_source: restore.secrets_from_a_source.unwrap_or(false),
            doc_whole: false,
            doc_focus: false,
            doc_editor: None,
            cell_focus: false,
            cell_editor: None,
            wallet: crate::settings::Wallet::default(),
            wallet_said: None,
            shut_groups: restore
                .shut_groups
                .clone()
                .unwrap_or_default()
                .into_iter()
                .collect(),
            focus_back: false,
            menu: None,
            mru: Vec::new(),
            panel_hidden: restore.panel_hidden.unwrap_or(false),
            confirm_conn_rm: None,
            naming: None,
            save_name,
            session_dirty: false,
            session_written: None,
            log_unread: 0,
            respawn_attempts: 0,
            respawn_at: None,
            store_ok: false,
            store_path: String::new(),
            access: Vec::new(),
            script_names: Vec::new(),
            scripts: Vec::new(),
            script_runs: HashMap::new(),
            scripts_reopened: false,
            chart_hover: None,
            chart_bounds: None,
            multi: None,
            multi_advance: None,
            settings_dirty: false,
            icon_font_chosen: restore.icon_font.is_some(),
            font_asked,
            icon_asked,
            inspecting: None,
            inspected: None,
            inspect_acts: None,
            inspect_error: None,
            act_confirm: None,
            approvals: Vec::new(),
            approvals_at: None,
            saved: Vec::new(),
            conns: Vec::new(),
            open_nodes: HashSet::new(),
            node_fields: HashMap::new(),
            node_indexes: HashMap::new(),
            node_asked: HashSet::new(),
            node_sample: HashMap::new(),
            node_sample_cols: HashMap::new(),
            sample_calls: HashMap::new(),
            tabs: Vec::new(),
            active: 0,
            next_tab: 1,
            tab_scroll: gpui::ScrollHandle::new(),
            tab_shown: std::cell::Cell::new(None),
            pending: HashMap::new(),
            calls: HashMap::new(),
            board_calls: HashMap::new(),
            pending_tile_text: None,
            dragging: None,
            canvas_w: 900.0,
            call_tasks: HashMap::new(),
            tasks: Vec::new(),
            next_task: 1,
            drawer: None,
            rail: Rail::Connections,
            status: "starting the engine…".into(),
            log: std::collections::VecDeque::new(),
            restore: restore.clone(),
            filter,
            inputs: HashMap::new(),
            editors: HashMap::new(),
            console,
            history: Vec::new(),
            history_filter,
            audit: Vec::new(),
            audit_mode: "full".into(),
            audit_filter,
            audit_open: None,
            board_name,
            tile_text,
            board_time_col,
            board_time_from,
            board_time_to,
            scale: Metrics::new(restore.font_size.unwrap_or(crate::metrics::DEFAULT_BASE))
                .with_icon(match restore.icon_size {
                    // A value equal to a default this client has shipped is
                    // treated as NOT CHOSEN. The session has always written the
                    // size out, picked or not, so nobody is distinguishable as
                    // "never chose one" — and without this a raised default
                    // would reach nobody who had ever opened the window.
                    // Nobody types a size by hand to exactly the number it
                    // already was.
                    Some(v) if crate::metrics::SHIPPED_ICON_DEFAULTS.contains(&v) => {
                        crate::metrics::DEFAULT_ICON
                    }
                    Some(v) => v,
                    None => crate::metrics::DEFAULT_ICON,
                })
                .with_panel(restore.panel_w),
            metrics: Vec::new(),
            metrics_conn: None,
            metrics_error: None,
            metrics_every: None,
            metrics_at: None,
            metrics_inflight: false,
            palette_open: false,
            palette_input,
            palette_sel: 0,
            toasts: Vec::new(),
            next_toast: 1,
            resizing: None,
            panel_drag: None,
            grid_scroll: gpui::ScrollHandle::new(),
            grid_rows: gpui::UniformListScrollHandle::new(),
            grid_overflow: std::cell::Cell::new(0.0),
            tab_overflow: std::cell::Cell::new(0.0),
            tree_scroll: gpui::ScrollHandle::new(),
            json_scroll: gpui::ScrollHandle::new(),
            vbar_drag: std::cell::Cell::new(false),
            hbar_drag: std::cell::Cell::new(false),
            lang,
            json_indent: restore.json_indent.unwrap_or(4).clamp(2, 4),
            themes: theme::discover(),
            profiles: std::collections::BTreeMap::new(),
            profile_window: None,
            settings_window: None,
            profile_users: std::collections::BTreeMap::new(),
            aws_profiles: Vec::new(),
            char_ratio: char_ratio(cx, &font_family),
            missing_glyphs: missing_in(cx, &icon_family),
            icon_family,
            font_family,
            focus: cx.focus_handle(),
            export_open: false,
            export_format: Format::Csv,
            export_path,
            form_window: None,
            confirm: None,
        };

        // The placeholders too, at startup: the language comes out of the
        // session AFTER the fields were built.
        w.relabel_inputs(cx);

        w.rail = match w.restore.rail.as_str() {
            "history" => Rail::History,
            "audit" => Rail::Audit,
            "instance" => Rail::Instance,
            "tasks" => Rail::Tasks,
            "scripts" => Rail::Scripts,
            // "settings" is no longer a panel — the gear opens a window. A
            // session saved while it WAS a panel would otherwise restore to a
            // view that nothing can leave, because the rail no longer has a
            // button that selects it.
            _ => Rail::Connections,
        };
        // The history panel is empty until it is asked for, and if that is the
        // panel being restored it should not open blank.
        let want_history = w.rail == Rail::History;
        let want_audit = w.rail == Rail::Audit;

        match Engine::spawn(None) {
            Ok(engine) => match engine.hello(BLOCKING) {
                Ok(hello) => {
                    w.status = format!(
                        "{} {} — protocol {}, {} drivers",
                        hello.engine.as_deref().unwrap_or("engine"),
                        hello.version.as_deref().unwrap_or("?"),
                        hello.proto,
                        hello.drivers.len()
                    );
                    w.hello = Some(hello);
                    w.engine = Some(engine);
                    w.ask(Pending::StoreStatus, "store.status", json!({}));
                    w.ask(Pending::Connections, "store.connections.list", json!({}));
                    if want_history {
                        w.ask(Pending::History, "store.history.list", json!({ "limit": 200 }));
                    }
                    if want_audit {
                        w.ask(Pending::Audit, "store.audit.list", json!({ "limit": 300 }));
                    }
                }
                Err(e) => w.fatal = Some(e.to_string()),
            },
            Err(e) => w.fatal = Some(e.to_string()),
        }

        // The session is written from `pump` on a 500 ms debounce, so a change
        // made in the last half second would be lost on the way out. Written
        // once more here, unconditionally — this is the one moment where the
        // cost of a file write does not matter.
        cx.on_app_quit(|w: &mut Workspace, _| {
            w.write_session();
            async {}
        })
        .detach();

        // The engine answers on its own schedule, so the view polls it. A timer
        // rather than a blocking read: the window stays live while a query runs,
        // which is the whole point of the engine being another process.
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(40)).await;
            if this.update(cx, |w: &mut Workspace, cx| w.pump(cx)).is_err() {
                break;
            }
        })
        .detach();

        w
    }

    // ── engine ───────────────────────────────────────────────────────────────

    fn ask(&mut self, what: Pending, method: &str, params: Value) {
        let Some(engine) = &self.engine else { return };
        match engine.send(method, params) {
            Ok(id) => {
                self.pending.insert(id, what);
            }
            Err(e) => self.fatal = Some(format!("lost the engine: {e}")),
        }
    }

    fn meta(&self, driver: &str) -> Option<&DriverMeta> {
        self.hello.as_ref()?.drivers.iter().find(|d| d.kind == driver)
    }

    /// Start the engine again after it exited, and pick the session back up.
    ///
    /// A short `hello` rather than the startup one: this runs on the window's
    /// thread, and fifteen seconds of a frozen window while a broken engine
    /// fails to answer is worse than saying so quickly and trying again.
    fn try_respawn(&mut self, _cx: &mut Context<Self>) {
        const RESPAWN_HELLO: Duration = Duration::from_secs(3);
        match Engine::spawn(None).and_then(|e| e.hello(RESPAWN_HELLO).map(|h| (e, h))) {
            Ok((engine, hello)) => {
                self.status = format!(
                    "{} {} — protocol {}, {} drivers",
                    hello.engine.as_deref().unwrap_or("engine"),
                    hello.version.as_deref().unwrap_or("?"),
                    hello.proto,
                    hello.drivers.len()
                );
                self.hello = Some(hello);
                self.engine = Some(engine);
                self.respawn_attempts = 0;
                self.fatal = None;
                self.toast(self.tr("engine.back").to_string(), false);
                // The saved list comes first: reconnecting what was open is
                // done from `restore.connections` once it arrives (see
                // `Pending::Connections`), which is the same path a cold start
                // takes.
                self.ask(Pending::StoreStatus, "store.status", json!({}));
                self.ask(Pending::Connections, "store.connections.list", json!({}));
            }
            Err(e) => {
                self.respawn_attempts += 1;
                match respawn_delay(self.respawn_attempts) {
                    Some(d) => {
                        self.status = format!("the engine would not start ({e}) — trying again…");
                        self.respawn_at = Some(std::time::Instant::now() + d);
                    }
                    // Out of tries: this is the one case that is fatal, and it
                    // says what went wrong rather than "restart".
                    None => {
                        self.fatal = Some(
                            self.tr("engine.gone").replace("{why}", &e.to_string()),
                        );
                    }
                }
            }
        }
    }

    /// Put a line in the log, and count it if it is one somebody should see.
    ///
    /// `info` is background noise — what connected, what moved. `warn` and
    /// `error` are the ones that mean something went differently than asked,
    /// and those raise the unread count until the Tasks panel is opened.
    fn log_push(&mut self, level: &str, text: String) {
        if crate::workspace::counts_as_unread(level) {
            self.log_unread += 1;
        }
        self.log.push_back((level.to_string(), text));
        if self.log.len() > LOG_KEEP {
            self.log.pop_front();
        }
    }

    fn live(&self, name: &str) -> Option<&Live> {
        self.conns.iter().find(|c| c.name == name)
    }

    /// The connection a command without a tab of its own belongs to: the active
    /// tab's, falling back to the only one open. See [`pick_target`].
    fn target_conn(&self) -> Option<String> {
        let open: Vec<String> = self.conns.iter().map(|c| c.name.clone()).collect();
        let active = self.tabs.get(self.active).map(|t| t.conn_name.as_str());
        pick_target(active, &open)
    }

    /// The driver metadata for a connection BY NAME — what a board needs to ask
    /// the driver how it spells a time window.
    fn meta_of(&self, conn: &str) -> Option<&DriverMeta> {
        let driver = self
            .conns
            .iter()
            .find(|c| c.name == conn)
            .map(|c| c.driver.as_str())
            .or_else(|| {
                self.saved
                    .iter()
                    .find(|c| c.name == conn)
                    .map(|c| c.driver.as_str())
            })?;
        self.meta(driver)
    }

    fn pump(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        // The session, if something asked for it to be written — see `remember`.
        self.flush_session();
        if self.engine.is_none() {
            if let Some(due) = self.respawn_at {
                if std::time::Instant::now() >= due {
                    self.respawn_at = None;
                    self.try_respawn(cx);
                    changed = true;
                }
            }
        }
        if let Some(words) = self.pending_tile_text.take() {
            self.tile_text.update(cx, |i, cx| i.set_text(words, cx));
        }
        self.poll_metrics();
        self.poll_board();
        self.poll_approvals();
        self.reopen_scripts(cx);
        // What the settings window shows, pushed from HERE rather than from
        // whoever changed it — see `poke_settings`.
        self.flush_settings(cx);
        loop {
            let Some(engine) = &self.engine else { break };
            let Some(msg) = engine.try_recv() else { break };
            changed = true;
            match msg {
                Message::Closed => {
                    // **The window outlives the engine, and now it says so by
                    // acting.** The drivers run in another process so that one
                    // of them dying takes nothing else with it; telling the
                    // person to restart threw that away. What was connected is
                    // remembered, the tabs stop pretending to run, and the
                    // engine is started again on a widening delay.
                    self.restore.connections =
                        self.conns.iter().map(|c| c.name.clone()).collect();
                    self.engine = None;
                    self.conns.clear();
                    for tab in self.tabs.iter_mut().filter(|t| t.state == RunState::Running) {
                        tab.state = RunState::Failed;
                        tab.error = Some("the engine exited".into());
                    }
                    for task in self.tasks.iter_mut().filter(|t| t.running()) {
                        task.finish(Duration::from_millis(0), Some("the engine exited".into()));
                    }
                    self.status = self.tr("engine.restarting").to_string();
                    self.toast(self.tr("engine.restarting").to_string(), true);
                    self.respawn_at =
                        respawn_delay(self.respawn_attempts).map(|d| std::time::Instant::now() + d);
                    break;
                }
                Message::Notification { method, params } => self.on_notification(&method, params),
                Message::Response { id, result } => {
                    let Some(what) = self.pending.remove(&id) else { continue };
                    match result {
                        Ok(v) => self.on_result(what, v, cx),
                        Err(e) => self.on_error(what, e, cx),
                    }
                }
            }
        }
        // A running task's clock moves even when nothing arrived, so the
        // duration beside it is not frozen at the moment it started.
        // A step of a multi-statement run that has just finished. Noted while
        // the notification was read and acted on HERE, because starting the
        // next statement opens a tab and an editor — which needs the window,
        // and `on_notification` does not have it.
        if let Some((tab, ok)) = self.multi_advance.take() {
            self.multi_done(tab, ok, cx);
            changed = true;
        }
        if changed || self.tasks.iter().any(|t| t.running()) {
            cx.notify();
        }
    }

    fn on_notification(&mut self, method: &str, params: Value) {
        match method {
            "query.state" => {
                let Ok(st) = serde_json::from_value::<QueryState>(params) else { return };
                // A board tile's call first: a board has as many results at once
                // as it has charts, and none of them is the tab's one result.
                if let Some(&(tab, tile)) = self.board_calls.get(&st.call_id) {
                    let want_page = match st.state.as_str() {
                        "done" => true,
                        "failed" | "cancelled" => false,
                        _ => return,
                    };
                    if let Some(p) = self.pane_mut(tab, tile) {
                        p.state = match st.state.as_str() {
                            "done" => RunState::Done,
                            "failed" => RunState::Failed,
                            _ => RunState::Cancelled,
                        };
                        p.error = st.error.clone();
                    }
                    if want_page {
                        let call_id = st.call_id;
                        self.ask(
                            Pending::BoardPage { tab, tile },
                            "query.page",
                            json!({ "call_id": call_id, "from": 0, "n": PAGE }),
                        );
                    }
                    return;
                }
                // A sample's call next: it belongs to a node in the tree, not
                // to a tab, so nothing below would find it.
                if let Some(key) = self.sample_calls.remove(&st.call_id) {
                    match st.state.as_str() {
                        "done" => {
                            let call_id = st.call_id;
                            self.ask(
                                Pending::NodeSamplePage { key, call_id },
                                "query.page",
                                json!({ "call_id": call_id, "from": 0, "n": NODE_SAMPLE }),
                            );
                        }
                        "failed" | "cancelled" => {
                            // Nothing is remembered for the key: an empty sample
                            // cached here is a node that never shows its types
                            // again, however many times it is expanded.
                            let call_id = st.call_id;
                            self.ask(
                                Pending::Ignore("release"),
                                "query.release",
                                json!({ "call_id": call_id }),
                            );
                            if let Some(e) = st.error.clone() {
                                self.log_push("warn", format!("sample failed: {e}"));
                            }
                        }
                        // Still running: put it back and wait for the next word.
                        _ => {
                            self.sample_calls.insert(st.call_id, key);
                        }
                    }
                    return;
                }
                // A call whose TAB is gone — closed, or re-run under a new
                // call — still has a task watching it, and that task has to be
                // told. Before this the state arrived, found no tab, returned,
                // and the task counted upwards until the window closed; and
                // `pump()` keeps repainting while any task runs.
                // THE TREE IS NOW WRONG, and the engine says so. Re-read it
                // for the connection this ran on: a collection somebody just
                // made is not in the list anybody is looking at, and a client
                // that waits to be told to refresh is a client that shows a
                // table which is no longer there.
                if st.schema_changed && st.state == "done" {
                    let conn = self
                        .calls
                        .get(&st.call_id)
                        .and_then(|tab| self.tabs.iter().find(|t| t.id == *tab))
                        .map(|t| t.conn_name.clone());
                    if let Some(name) = conn {
                        if let Some(id) = self.live(&name).map(|l| l.conn_id) {
                            self.ask(
                                Pending::Structure { name },
                                "schema.structure",
                                json!({ "conn_id": id }),
                            );
                        }
                    }
                }
                let Some(&tab_id) = self.calls.get(&st.call_id) else {
                    if let crate::workspace::Settle::Finished(err) =
                        crate::workspace::task_settled(&st.state, st.error.as_deref())
                    {
                        if let Some(task_id) = self.call_tasks.remove(&st.call_id) {
                            if let Some(t) = self.tasks.iter_mut().find(|t| t.id == task_id) {
                                t.finish(Duration::from_millis(st.ms), err);
                            }
                        }
                        // And let the buffer go: nothing is left to page it.
                        let call_id = st.call_id;
                        self.ask(
                            Pending::Ignore("release"),
                            "query.release",
                            json!({ "call_id": call_id }),
                        );
                    }
                    return;
                };
                let want_page = {
                    let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) else { return };
                    tab.ms = st.ms;
                    match st.state.as_str() {
                        "done" => {
                            tab.state = RunState::Done;
                            tab.affected = st.affected;
                            tab.error = None;
                            true
                        }
                        "failed" => {
                            tab.state = RunState::Failed;
                            // An engine that refuses an unconfirmed statement
                            // says why: that sentence becomes the tab's own
                            // confirmation, not a red line to read twice.
                            match st.error.as_deref().and_then(needs_confirm_from_error) {
                                Some(reason) => {
                                    tab.confirm = Some((tab.ran.clone(), reason));
                                    tab.error = None;
                                }
                                None => tab.error = st.error.clone(),
                            }
                            false
                        }
                        "cancelled" => {
                            tab.state = RunState::Cancelled;
                            false
                        }
                        _ => false,
                    }
                };
                if let Some(&task_id) = self.call_tasks.get(&st.call_id) {
                    if let crate::workspace::Settle::Finished(err) =
                        crate::workspace::task_settled(&st.state, st.error.as_deref())
                    {
                        self.call_tasks.remove(&st.call_id);
                        if let Some(t) = self.tasks.iter_mut().find(|t| t.id == task_id) {
                            t.finish(Duration::from_millis(st.ms), err);
                        }
                    }
                }
                if want_page {
                    let call_id = st.call_id;
                    self.ask(
                        Pending::Page { tab: tab_id },
                        "query.page",
                        json!({ "call_id": call_id, "from": 0, "n": PAGE }),
                    );
                }
                // **File it in the history, with a row count that is true.**
                //
                // A WRITE knows its count now: `affected` is what the engine
                // answers for one. A READ does not — `affected` is empty for a
                // select, and this used to file every read with no count at
                // all. A read is filed when its first page arrives, where the
                // total (or the rows actually handed over) is known. A failure
                // and a cancellation are filed here, because no page follows
                // one.
                match st.state.as_str() {
                    "failed" | "cancelled" => self.record_run(tab_id, &st.state, st.ms, None),
                    "done" if st.affected.is_some() => {
                        self.record_run(tab_id, "done", st.ms, st.affected)
                    }
                    _ => {}
                }
                // And if a multi-statement run was waiting on this tab, say so.
                // `pump` acts on it: the next statement needs a tab and an
                // editor, which need the window.
                if self.multi.as_ref().and_then(|m| m.waiting) == Some(tab_id) {
                    if let crate::workspace::Settle::Finished(_) =
                        crate::workspace::task_settled(&st.state, st.error.as_deref())
                    {
                        self.multi_advance = Some((tab_id, st.state == "done"));
                    }
                }
            }
            "daemon.log" => {
                let level = params.get("level").and_then(Value::as_str).unwrap_or("info").to_string();
                let message = params.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                self.log_push(&level, message);
            }
            // What somebody's own code PRINTS, as it prints it.
            //
            // A hook's output carries the moment it ran at (`hook`), and it
            // goes in the log for the same reason the engine's own lines do: a
            // PreConnect hook that is about to refuse the connection should be
            // readable WHILE it runs, not only once the connection has failed
            // with a message about an exit code.
            //
            // `stderr` is a WARNING, not an error: a script writing to stderr
            // is a script talking, and only its exit status says whether it
            // went wrong. Colouring every line red would make a chatty hook
            // look like a broken one.
            "script.output" => {
                let text = params.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                if text.trim().is_empty() {
                    return;
                }
                let err = params.get("stream").and_then(Value::as_str) == Some("stderr");
                // A SCRIPT TAB's own output goes to that tab, which is where
                // somebody pressed Run and is looking.
                if let Some(run_id) = params.get("run_id").and_then(Value::as_u64) {
                    if let Some(&tab) = self.script_runs.get(&run_id) {
                        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                            if let Some(sc) = t.script.as_mut() {
                                sc.push(err, text);
                                return;
                            }
                        }
                    }
                }
                match params.get("hook").and_then(Value::as_str) {
                    Some(when) => {
                        self.log_push(if err { "warn" } else { "info" }, format!("{when}: {text}"))
                    }
                    None => self.log_push(if err { "warn" } else { "info" }, text),
                }
            }
            // A script finished, one way or another.
            "script.state" => {
                let Some(run_id) = params.get("run_id").and_then(Value::as_u64) else { return };
                let state = params.get("state").and_then(Value::as_str).unwrap_or("done");
                let ms = params.get("ms").and_then(Value::as_u64).unwrap_or(0);
                let code = params.get("code").and_then(Value::as_i64);
                let error = params.get("error").and_then(Value::as_str);
                let name = params.get("name").and_then(Value::as_str).unwrap_or("a script");
                let said = match (error, code) {
                    (Some(e), _) => format!("{state} after {ms} ms \u{2014} {e}"),
                    (None, Some(c)) => format!("{state} after {ms} ms (exit {c})"),
                    (None, None) => format!("{state} after {ms} ms"),
                };
                match self.script_runs.remove(&run_id) {
                    Some(tab) => {
                        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                            if let Some(sc) = t.script.as_mut() {
                                sc.run_id = None;
                                sc.ended = Some(said.clone());
                            }
                        }
                        self.status = format!("{name}: {said}");
                    }
                    // A HOOK's run, or a script somebody started elsewhere:
                    // the log is where that belongs.
                    None => self.log_push(
                        if error.is_some() { "warn" } else { "info" },
                        format!("{name}: {said}"),
                    ),
                }
            }
            _ => {}
        }
    }

    fn on_result(&mut self, what: Pending, v: Value, cx: &mut Context<Self>) {
        match what {
            Pending::StoreStatus => {
                self.store_ok = v.get("available").and_then(Value::as_bool).unwrap_or(false);
                self.store_path = v
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                // Warm the saved tunnels as soon as the store answers, so the
                // FIRST connection window already knows about them. Asking when
                // the window opens is too late: the answer arrives after it is
                // drawn, and it drew "no saved tunnels yet" at somebody who has
                // one.
                if self.store_ok {
                    self.ask_profiles();
                }
            }
            Pending::Connections => {
                self.saved =
                    serde_json::from_value(v.get("connections").cloned().unwrap_or(json!([]))).unwrap_or_default();
                // Nothing saved at all: the only useful thing a database client
                // can do on a first run is offer to describe a database. Shown
                // once, and only when the store is working — an unreachable
                // store is a different problem and a form would not fix it.
                if self.saved.is_empty() && self.store_ok && self.form_window.is_none() {
                    self.open_form(None, cx);
                }
                // Reopen what was open. Only now: before the saved list arrived
                // there was nothing to look a name up in.
                let want: Vec<String> = self
                    .restore
                    .connections
                    .iter()
                    .filter(|n| self.saved.iter().any(|s| &&s.name == n))
                    .cloned()
                    .collect();
                for name in want {
                    if !self.conns.iter().any(|c| c.name == name) {
                        self.connect(&name);
                    }
                }
            }
            Pending::Connect { name, driver } => {
                let conn_id = v.get("conn_id").and_then(Value::as_u64).unwrap_or(0);
                self.conns.retain(|c| c.name != name);
                self.conns.push(Live {
                    name: name.clone(),
                    driver,
                    conn_id,
                    encrypted: v.get("encrypted").and_then(Value::as_bool).unwrap_or(false),
                    tunneled: v.get("tunneled").and_then(Value::as_bool).unwrap_or(false),
                    nodes: Vec::new(),
                    queries: Vec::new(),
                    charts: Vec::new(),
                    boards: Vec::new(),
                });
                self.status = format!("connected: {name}");
                // Said once, out loud, at the moment it becomes true. The
                // padlock in the row says it from then on, but a person who
                // just typed a password deserves to be told before they type
                // the next statement.
                if !crate::workspace::link_label(
                    v.get("encrypted").and_then(Value::as_bool).unwrap_or(false),
                    v.get("tunneled").and_then(Value::as_bool).unwrap_or(false),
                )
                .safe
                {
                    let warn = format!("{name}: {}", self.lang.tr("toast.plaintext"));
                    self.toast(warn, true);
                }
                self.remember();
                self.ask(
                    Pending::Dashboards { conn: name.clone() },
                    "store.dashboards.list",
                    json!({ "conn": name }),
                );
                self.ask(
                    Pending::Structure { name },
                    "schema.structure",
                    json!({ "conn_id": conn_id }),
                );
            }
            Pending::Disconnect { name } => {
                self.conns.retain(|c| c.name != name);
                self.status = format!("disconnected: {name}");
                self.remember();
            }
            Pending::Structure { name } => {
                let nodes: Vec<Node> =
                    serde_json::from_value(v.get("nodes").cloned().unwrap_or(json!([]))).unwrap_or_default();
                if let Some(c) = self.conns.iter_mut().find(|c| c.name == name) {
                    c.nodes = nodes;
                }
                self.reopen_tabs_for(&name, cx);
            }
            Pending::Execute { tab, task } => {
                let call_id = v.get("call_id").and_then(Value::as_u64).unwrap_or(0);
                self.calls.insert(call_id, tab);
                self.call_tasks.insert(call_id, task);
                if let Some(t) = self.tasks.iter_mut().find(|t| t.id == task) {
                    t.call_id = Some(call_id);
                }
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    t.call_id = Some(call_id);
                    t.state = RunState::Running;
                }
            }
            Pending::Page { tab } => {
                if !v.get("ready").and_then(Value::as_bool).unwrap_or(false) {
                    return;
                }
                let Ok(page) = serde_json::from_value::<lode_proto::Page>(v) else { return };
                let mut filing = None;
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    t.columns = page.columns;
                    t.rows = page.rows;
                    t.from = page.from;
                    t.has_more = page.has_more;
                    t.total = page.total;
                    t.affected = page.affected.or(t.affected);
                    // **What belonged to the OLD result goes.** A sort is over
                    // a column this result may not have; a selected row and an
                    // open detail are indexes into rows that are gone. Left
                    // alone, the grid drew a highlight on whatever row happened
                    // to be in that position, or showed a detail panel of the
                    // previous result's values beside the new ones.
                    t.sort = None;
                    let n = t.rows.len();
                    t.selected = t.selected.filter(|i| *i < n);
                    t.detail = t.detail.filter(|i| *i < n);
                    if !t.recorded {
                        filing = Some((t.ms, t.total.map(|v| v as u64).or(Some(n as u64))));
                    }
                }
                // A read's row count is known HERE and nowhere earlier.
                if let Some((ms, rows)) = filing {
                    self.record_run(tab, "done", ms, rows);
                }
            }
            Pending::Ignore(_) => {}
            Pending::FormTest { stage, form } => {
                let detail = v.get("detail").and_then(Value::as_str).unwrap_or("ok").to_string();
                let ms = v.get("ms").and_then(Value::as_u64).unwrap_or(0);
                let _ = form.update(cx, |f, cx| {
                    f.test_answer(stage, Ok(format!("{detail} ({ms} ms)")), cx)
                });
            }
            Pending::VaultPut { field, name, form } => {
                let _ = form.update(cx, |f, cx| f.stored_in_keyring(&field, &name, cx));
                self.toast(format!("stored as {name}"), false);
            }
            Pending::Metrics { conn } => {
                self.metrics =
                    serde_json::from_value(v.get("metrics").cloned().unwrap_or(json!([])))
                        .unwrap_or_default();
                self.metrics_conn = Some(conn);
                self.metrics_error = None;
                self.metrics_at = Some(Instant::now());
                self.metrics_inflight = false;
            }
            Pending::History => {
                self.history =
                    serde_json::from_value(v.get("history").cloned().unwrap_or(json!([]))).unwrap_or_default();
            }
            Pending::Audit => {
                self.audit =
                    serde_json::from_value(v.get("audit").cloned().unwrap_or(json!([]))).unwrap_or_default();
                // An engine from before the audit log answers without a mode,
                // and the honest reading of that is that nothing is withheld.
                self.audit_mode = v
                    .get("mode")
                    .and_then(|m| m.as_str())
                    .unwrap_or("full")
                    .to_string();
            }
            Pending::SavedCharts { conn } => {
                let cs: Vec<SavedChart> =
                    serde_json::from_value(v.get("charts").cloned().unwrap_or(json!([])))
                        .unwrap_or_default();
                if let Some(c) = self.conns.iter_mut().find(|c| c.name == conn) {
                    c.charts = cs;
                }
            }
            Pending::Dashboards { conn } => {
                let names: Vec<String> = v
                    .get("dashboards")
                    .and_then(|d| d.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|d| d.get("name").and_then(Value::as_str).map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(c) = self.conns.iter_mut().find(|c| c.name == conn) {
                    c.boards = names;
                }
            }
            Pending::Board { tab } => {
                let raw = v.get("dashboard").cloned().unwrap_or(Value::Null);
                let stale = v.get("stale").and_then(Value::as_str).map(str::to_string);
                let columns = v.get("columns").and_then(Value::as_u64).unwrap_or(12) as u32;
                let dash: Dashboard = serde_json::from_value(raw).unwrap_or_default();
                let conn = self.tabs.iter().find(|t| t.id == tab).map(|t| t.conn_name.clone());
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    if let Some(b) = t.board.as_mut() {
                        b.dash = dash;
                        b.stale = stale;
                        b.columns = columns;
                        b.panes.clear();
                        b.dirty = false;
                    }
                }
                // The charts come next, and only then can anything be run: a
                // tile holds a NAME, and the statement behind it lives with the
                // saved chart.
                if let Some(conn) = conn {
                    self.ask(
                        Pending::BoardCharts { tab },
                        "store.charts.list",
                        json!({ "conn": conn }),
                    );
                }
            }
            Pending::BoardCharts { tab } => {
                let cs: Vec<SavedChart> =
                    serde_json::from_value(v.get("charts").cloned().unwrap_or(json!([]))).unwrap_or_default();
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    if let Some(b) = t.board.as_mut() {
                        b.charts = cs;
                    }
                }
                self.run_board(tab);
            }
            Pending::BoardRun { tab, tile } => {
                let call_id = v.get("call_id").and_then(Value::as_u64).unwrap_or(0);
                self.board_calls.insert(call_id, (tab, tile));
                if let Some(p) = self.pane_mut(tab, tile) {
                    p.call_id = Some(call_id);
                    p.state = RunState::Running;
                }
            }
            Pending::BoardPage { tab, tile } => {
                if !v.get("ready").and_then(Value::as_bool).unwrap_or(false) {
                    return;
                }
                let Ok(page) = serde_json::from_value::<lode_proto::Page>(v) else { return };
                if let Some(p) = self.pane_mut(tab, tile) {
                    p.columns = page.columns;
                    p.rows = page.rows;
                }
            }
            Pending::BoardSaved { tab } => {
                // The engine hands back the board it ACTUALLY stored, with the
                // time range canonicalised. Taking that back rather than keeping
                // what was sent is what stops a range reading one way here and
                // another after a reload.
                if let Ok(d) = serde_json::from_value::<Dashboard>(v.get("dashboard").cloned().unwrap_or(Value::Null))
                {
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                        if let Some(b) = t.board.as_mut() {
                            b.dash = d;
                            b.dirty = false;
                            b.stale = None;
                        }
                    }
                }
                let conn = self.tabs.iter().find(|t| t.id == tab).map(|t| t.conn_name.clone());
                if let Some(conn) = conn {
                    self.ask(
                        Pending::Dashboards { conn: conn.clone() },
                        "store.dashboards.list",
                        json!({ "conn": conn }),
                    );
                }
                self.toast(self.tr("toast.board_saved"), false);
            }
            Pending::SavedQueries { conn } => {
                let qs: Vec<SavedQuery> =
                    serde_json::from_value(v.get("queries").cloned().unwrap_or(json!([]))).unwrap_or_default();
                if let Some(c) = self.conns.iter_mut().find(|c| c.name == conn) {
                    c.queries = qs;
                }
            }
            Pending::Columns { tab } => {
                let cols: Vec<TableColumn> =
                    serde_json::from_value(v.get("columns").cloned().unwrap_or(json!([])))
                        .unwrap_or_default();
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    t.meta_columns = cols;
                }
            }
            Pending::Indexes { tab } => {
                let idx: Vec<Index> =
                    serde_json::from_value(v.get("indexes").cloned().unwrap_or(json!([])))
                        .unwrap_or_default();
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    t.indexes = idx;
                }
            }
            Pending::ExportPage => {
                if !v.get("ready").and_then(Value::as_bool).unwrap_or(false) {
                    return;
                }
                if let Ok(page) = serde_json::from_value::<lode_proto::Page>(v) {
                    self.export_page(page, cx);
                }
            }
            Pending::AccessList => {
                self.access =
                    v.get("providers").and_then(|x| x.as_array()).cloned().unwrap_or_default();
                self.poke_settings(cx);
            }
            Pending::Approvals => {
                let was = self.approvals.len();
                self.approvals =
                    v.get("approvals").and_then(|x| x.as_array()).cloned().unwrap_or_default();
                // SAID once, when one arrives. The count in the status line is
                // for afterwards; a thing waiting for a person needs telling
                // the person, not a number they have to notice.
                if self.approvals.len() > was {
                    self.toast(
                        format!("{} statement(s) waiting for your answer", self.approvals.len()),
                        true,
                    );
                }
                self.poke_settings(cx);
            }
            Pending::AccessTest { profile } => {
                // The ENGINE's own words about what it got, not a tick: "it
                // worked" tells nobody which identity they are now using.
                let detail = v
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("resolved")
                    .to_string();
                self.status = format!("{profile}: {detail}");
                self.toast(format!("{profile}: {detail}"), false);
            }
            Pending::AccessImport { profile } => {
                self.toast(format!("imported {profile}"), false);
                // It became a profile; the lists that show profiles are asked
                // again rather than left to be refreshed by hand.
                self.ask_profiles();
            }
            Pending::DiagramColumns { tab, table, schema } => {
                let cols: Vec<TableColumn> =
                    serde_json::from_value(v.get("columns").cloned().unwrap_or(json!([])))
                        .unwrap_or_default();
                if let Some(d) = self
                    .tabs
                    .iter_mut()
                    .find(|t| t.id == tab)
                    .and_then(|t| t.diagram.as_mut())
                {
                    d.waiting = d.waiting.saturating_sub(1);
                    d.tables.push(crate::diagram::Table {
                        name: table,
                        schema,
                        columns: cols
                            .into_iter()
                            .map(|c| crate::diagram::Col {
                                name: c.name,
                                primary: c.primary,
                                points_at: c.references.map(|r| r.table),
                            })
                            .collect(),
                        at: (0.0, 0.0),
                    });
                    // IN NAME ORDER as they arrive, because they arrive in
                    // whatever order the engine answers and a picture that
                    // depends on that is a picture that is different every
                    // time.
                    d.tables.sort_by(|a, b| a.name.cmp(&b.name));
                }
            }
            Pending::Split { tab } => {
                let stmts: Vec<String> =
                    serde_json::from_value(v.get("statements").cloned().unwrap_or(json!([])))
                        .unwrap_or_default();
                match stmts.len() {
                    // Nothing to run. Not an error: an editor holding only a
                    // comment is somebody mid-thought.
                    0 => {}
                    1 => self.run_one(tab, stmts[0].clone()),
                    n => {
                        // ASKED FIRST. Running five statements because
                        // somebody pressed what they thought was "run this
                        // query" is the kind of surprise that ends in a
                        // restored backup.
                        let (conn, title) = self
                            .tabs
                            .iter()
                            .find(|t| t.id == tab)
                            .map(|t| (t.conn_name.clone(), t.title.clone()))
                            .unwrap_or_default();
                        self.multi = Some(Multi {
                            tab,
                            conn,
                            title,
                            stmts,
                            at: 0,
                            waiting: None,
                            asked: false,
                        });
                        self.status = format!("{n} statements");
                    }
                }
            }
            Pending::WalletForForm { field, form } => {
                let _ = form.update(cx, |f, cx| f.wallet_opened(field, cx));
                self.ask_wallet();
            }
            Pending::WalletStatus => {
                self.wallet = crate::settings::Wallet {
                    reachable: true,
                    exists: v.get("exists").and_then(Value::as_bool).unwrap_or(false),
                    locked: v.get("locked").and_then(Value::as_bool).unwrap_or(true),
                    proto: v.get("proto").and_then(Value::as_u64).unwrap_or(0) as u32,
                    why: None,
                };
                self.poke_settings(cx);
            }
            Pending::WalletDid { what } => {
                self.wallet_said = Some(format!("the wallet was {what}"));
                // ASKED AGAIN rather than assumed: the agent decides what it
                // is, and an unlock that went through is still an unlock that
                // can have timed out by the time this is drawn.
                self.ask_wallet();
                self.poke_settings(cx);
            }
            Pending::Inspect { name } => {
                // Only when it is still the view being looked at: an answer
                // that arrives after somebody pressed another chip would
                // otherwise fill that one's table with this one's rows.
                if self.inspecting.as_deref() == Some(name.as_str()) {
                    let columns: Vec<lode_proto::Column> =
                        serde_json::from_value(v.get("columns").cloned().unwrap_or(json!([])))
                            .unwrap_or_default();
                    let rows: Vec<Vec<Value>> =
                        serde_json::from_value(v.get("rows").cloned().unwrap_or(json!([])))
                            .unwrap_or_default();
                    // WHICH rows may be acted on, where the driver said. An
                    // absent list means all of them — an empty one would mean
                    // the opposite, which is why it is absent and not empty.
                    self.inspect_acts = v
                        .get("acts")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter().filter_map(Value::as_str).map(str::to_string).collect()
                        });
                    self.inspected = Some((columns, rows));
                    self.inspect_error = None;
                }
            }
            Pending::InstanceAct { name, key, confirm } => {
                if confirm {
                    let said = v
                        .get("detail")
                        .and_then(Value::as_str)
                        .unwrap_or("done")
                        .to_string();
                    self.toast(said, false);
                    // ASKED AGAIN, because the view has changed: a session
                    // that is gone must not stay in the list with a button
                    // that now does nothing.
                    self.inspect(&name);
                } else {
                    // The engine has said what it would do. A person decides.
                    let why = v
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("this cannot be undone")
                        .to_string();
                    self.act_confirm = Some((name, key, why));
                }
            }
            Pending::ScriptRun { tab } => {
                let run_id = v.get("run_id").and_then(Value::as_u64);
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    if let Some(sc) = t.script.as_mut() {
                        sc.run_id = run_id;
                    }
                }
                // WHOSE output is whose. The notification carries only the
                // run_id, so this is the only place the two can be tied
                // together — and without it a second script tab would show the
                // first one's lines.
                if let Some(id) = run_id {
                    self.script_runs.insert(id, tab);
                }
            }
            Pending::ScriptSaved { tab, name } => {
                self.toast(format!("saved {name}"), false);
                let conn = self
                    .tabs
                    .iter()
                    .find(|t| t.id == tab)
                    .and_then(|t| t.script.as_ref())
                    .map(|sc| sc.conn.clone())
                    .unwrap_or_default();
                self.ask(Pending::ScriptNames, "store.scripts.list", json!({ "conn": conn }));
            }
            Pending::ScriptNames => {
                self.scripts =
                    v.get("scripts").and_then(Value::as_array).cloned().unwrap_or_default();
                self.script_names = v
                    .get("scripts")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s.get("name").and_then(Value::as_str))
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
            }
            Pending::StoreImport => {
                let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
                let (c, q, h) = (n("connections"), n("queries"), n("history"));
                self.toast(
                    format!("imported {c} connection(s), {q} quer(ies), {h} history row(s)"),
                    false,
                );
                self.ask(Pending::Connections, "store.connections.list", json!({}));
            }
            Pending::ApprovalDecided => {
                self.ask(Pending::Approvals, "approvals.list", json!({ "state": "pending" }));
            }
            Pending::DdlCopy => {
                // Straight to the clipboard: the menu said "copy the DDL", and
                // opening a tab to show it would be a different answer.
                match v.get("ddl").and_then(Value::as_str) {
                    Some(ddl) if !ddl.trim().is_empty() => {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(ddl.to_string()));
                        self.toast(self.tr("toast.ddl_copied").to_string(), false);
                    }
                    _ => self.toast(self.tr("toast.no_ddl").to_string(), true),
                }
            }
            Pending::Ddl { tab } => {
                let ddl = v.get("ddl").and_then(|d| d.as_str()).map(str::to_string);
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    t.ddl = ddl;
                }
            }
            Pending::RowPlan { tab, row, key, set, delete, insert } => {
                // The statement held here is the ENGINE's. A client that showed
                // its own guess and then sent something else would be asking
                // about one thing and doing another.
                let statement = v
                    .get("statement")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string();
                let reason = v.get("reason").and_then(|r| r.as_str()).map(str::to_string);
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    t.pending_write =
                        Some(PendingWrite { statement, reason, key, set, delete, insert, row });
                    // The boxes close once the engine has described the write:
                    // what is on screen from here is the PLAN and the question
                    // about it, not the typing that produced it.
                    t.editing = None;
                    t.editing_doc = None;
                    // The new-row form closes the same way — and is put BACK
                    // if the question is answered with Cancel, with what was
                    // typed still in it. See `write_card`.
                    t.inserting = false;
                }
            }
            Pending::RowApply { tab } => {
                let n = v.get("affected").and_then(|a| a.as_u64()).unwrap_or(0);
                self.toast(format!("{n} row(s) written"), false);
                let mut written = Vec::new();
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    written = t
                        .pending_write
                        .take()
                        .filter(|p| p.insert)
                        .map(|p| p.set.iter().map(|(c, _)| c.clone()).collect())
                        .unwrap_or_default();
                    t.inserting = false;
                }
                // A row that WENT IN leaves its form empty: the next new row
                // is a new row, and the likeliest thing to do after adding one
                // is to add another, not to add the same one again.
                for c in written {
                    self.inputs.remove(&(tab, format!("new-{c}")));
                }
                // Read it back rather than patching the grid from what we sent:
                // a column with a default, a trigger or a type coercion means
                // the stored row is not always the row that was asked for.
                self.run_tab(tab, cx);
            }
            Pending::AwsProfiles => {
                // Names only. Which of them is usable, and why, is the engine's
                // to answer at connect time; a client repeating it here would be
                // a second opinion about somebody else's file.
                self.aws_profiles = v
                    .get("profiles")
                    .and_then(Value::as_array)
                    .map(|rows| {
                        rows.iter()
                            .filter_map(|r| r.get("name").and_then(Value::as_str))
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
            }
            Pending::Profiles { kind } => {
                let rows: Vec<ProfileRow> =
                    serde_json::from_value(v.get("profiles").cloned().unwrap_or(json!([])))
                        .unwrap_or_default();
                // Who depends on each, asked now rather than when somebody
                // presses delete: a warning that arrives after the action is a
                // report of damage.
                for r in &rows {
                    self.ask(
                        Pending::ProfileUsers { name: r.name.clone() },
                        "store.profiles.users",
                        json!({ "kind": kind, "name": r.name }),
                    );
                }
                self.profiles.insert(kind, rows);
                // A connection window already open was built from whatever was
                // cached when it opened — which on a first run is nothing. Hand
                // it the real list now rather than leaving it wrong until it is
                // closed and opened again.
                if kind == "tunnel" {
                    let names = self.profile_names("tunnel");
                    let specs: std::collections::BTreeMap<String, Value> = self
                        .profiles
                        .get("tunnel")
                        .map(|v| v.iter().map(|p| (p.name.clone(), p.spec.clone())).collect())
                        .unwrap_or_default();
                    if let Some(h) = self.form_window.clone() {
                        let _ = h.update(cx, |form, _, cx| {
                            form.profiles_arrived(names, specs, cx);
                        });
                    }
                }
                // And the settings window, which LISTS them: it opens asking
                // for both kinds, so without this it shows "none yet" over a
                // list that arrived a moment later.
                if let Some(h) = self.settings_window.clone() {
                    let (tun, prx) = (self.profile_rows("tunnel"), self.profile_rows("proxy"));
                    let _ = h.update(cx, |w, _, cx| w.profiles_arrived(tun, prx, cx));
                }
            }
            Pending::NodeColumns { key } => {
                let cols: Vec<TableColumn> =
                    serde_json::from_value(v.get("columns").cloned().unwrap_or(json!([])))
                        .unwrap_or_default();
                self.node_fields.insert(key, cols);
            }
            Pending::NodeIndexes { key } => {
                let idx: Vec<Index> =
                    serde_json::from_value(v.get("indexes").cloned().unwrap_or(json!([])))
                        .unwrap_or_default();
                self.node_indexes.insert(key, idx);
            }
            Pending::NodeSample { key } => {
                // **The page is NOT asked for here.** `query.execute` answers
                // with a call id the moment the statement is away, and a page
                // asked at that moment gets `{ready: false}` — which this code
                // read as "no rows" and remembered as an empty sample, so the
                // types never appeared and expanding the node again found the
                // empty answer cached. The call is remembered instead, and the
                // page is asked for when `query.state` says `done`.
                if let Some(call_id) = v.get("call_id").and_then(Value::as_u64) {
                    self.sample_calls.insert(call_id, key);
                }
            }
            Pending::NodeSamplePage { key, call_id } => {
                // The engine holds a call's buffer until it is released, and a
                // sample is read once and never paged again.
                self.ask(Pending::Ignore("release"), "query.release", json!({ "call_id": call_id }));
                let cols: Vec<String> = v
                    .get("columns")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|c| c.get("name").and_then(Value::as_str))
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let rows: Vec<Vec<Value>> =
                    serde_json::from_value(v.get("rows").cloned().unwrap_or(json!([])))
                        .unwrap_or_default();
                self.node_sample_cols.insert(key.clone(), cols);
                self.node_sample.insert(key, rows);
            }
            Pending::ConnQueryCount { name } => {
                let n = v.get("queries").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
                // Only fills in the question that is already up: an answer that
                // arrives after it was dismissed must not re-open it.
                if let Some((who, count)) = self.confirm_conn_rm.as_mut() {
                    if *who == name {
                        *count = Some(n);
                    }
                }
            }
            Pending::ConnRemoved { name } => {
                self.saved.retain(|c| c.name != name);
                self.ask(Pending::Connections, "store.connections.list", json!({}));
                self.toast(format!("removed connection: {name}"), false);
            }
            Pending::ProfileUsers { name } => {
                let users: Vec<String> =
                    serde_json::from_value(v.get("users").cloned().unwrap_or(json!([])))
                        .unwrap_or_default();
                self.profile_users.insert(name, users);
                // The settings window reads these off this window as it paints,
                // so it needs telling they are here, nothing more.
                self.poke_settings(cx);
            }
            Pending::ProfileSaved { kind } => {
                // Stored. The window goes and the list is asked for again, so a
                // saved profile is visible at once rather than after a refresh
                // somebody has to know about.
                self.close_profile(cx);
                self.ask(Pending::Profiles { kind }, "store.profiles.list", json!({ "kind": kind }));
                self.toast(format!("{kind} profile saved"), false);
            }
            Pending::ProfileRemoved { kind, name } => {
                // The engine says WHICH connections referred to it. Saying
                // nothing would leave somebody to find out by a failing connect.
                let users: Vec<String> =
                    serde_json::from_value(v.get("was_used_by").cloned().unwrap_or(json!([])))
                        .unwrap_or_default();
                if users.is_empty() {
                    self.toast(format!("removed the {kind} profile {name}"), false);
                } else {
                    let msg = format!(
                        "removed {name}, which {} still refer{} to: {}",
                        if users.len() == 1 { "1 connection" } else { "connections" },
                        if users.len() == 1 { "s" } else { "" },
                        users.join(", ")
                    );
                    self.toast(msg.clone(), true);
                    self.log_push("warn", msg);
                }
                self.ask(Pending::Profiles { kind }, "store.profiles.list", json!({ "kind": kind }));
            }
            Pending::ClassifyTab { tab, statement } => {
                match v.get("reason").and_then(Value::as_str) {
                    // Named a reason: the tab holds it, with the statement, and
                    // waits. Nothing is sent to the database yet.
                    Some(reason) => {
                        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                            t.confirm = Some((statement, reason.to_string()));
                        }
                    }
                    None => self.run_tab_confirmed(tab, &statement, false),
                }
            }
            Pending::Rename { to, driver, spec } => {
                // Renamed, and the engine says what moved with it. Now the spec
                // the window holds goes onto the row under its new name.
                let moved = v.get("moved").cloned().unwrap_or_else(|| json!({}));
                let total: u64 = moved
                    .as_object()
                    .map(|m| m.values().filter_map(Value::as_u64).sum())
                    .unwrap_or(0);
                if total > 0 {
                    self.log_push("info", format!("renamed to {to}; {total} saved items moved with it"),
                    );
                }
                self.ask(
                    Pending::FormSave { rename_from: None },
                    "store.connections.save",
                    json!({ "name": to, "driver": driver, "spec": spec }),
                );
            }
            Pending::FormSave { rename_from } => {
                // Stored under the new name: only now is the old one taken off.
                if let Some(old) = rename_from {
                    self.ask(
                        Pending::Ignore("rename"),
                        "store.connections.remove",
                        json!({ "name": old }),
                    );
                }
                // Now the window goes, and the panel is asked for the list again
                // so the new name and driver are there immediately — a save
                // somebody has to go and refresh to see is a save they are not
                // sure happened.
                self.close_form(cx);
                self.ask(Pending::Connections, "store.connections.list", json!({}));
                self.toast(self.tr("toast.conn_saved").to_string(), false);
            }
            Pending::Classify { conn, statement } => {
                match v.get("reason").and_then(Value::as_str) {
                    // The engine named a reason, so it is held and shown. The
                    // reason is what makes someone stop; a yes/no box would not.
                    Some(reason) => self.confirm = Some((conn, statement, reason.to_string())),
                    None => {
                        self.run_statement(&conn, &statement, cx);
                        self.console.update(cx, |i, cx| i.set_text("", cx));
                    }
                }
            }
        }
    }

    fn on_error(&mut self, what: Pending, e: String, cx: &mut Context<Self>) {
        match what {
            Pending::Execute { tab, task } => {
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    t.state = RunState::Failed;
                    t.error = Some(e.clone());
                }
                if let Some(t) = self.tasks.iter_mut().find(|t| t.id == task) {
                    let d = t.duration();
                    t.finish(d, Some(e.clone()));
                }
                // The grid shows the error in full; the toast is so it is seen
                // when the eye is somewhere else.
                self.toast(e.lines().next().unwrap_or("failed").to_string(), true);
            }
            Pending::Page { tab } => {
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    t.state = RunState::Failed;
                    t.error = Some(e);
                }
            }
            Pending::BoardRun { tab, tile } | Pending::BoardPage { tab, tile } => {
                if let Some(p) = self.pane_mut(tab, tile) {
                    p.state = RunState::Failed;
                    p.error = Some(e);
                }
            }
            Pending::Board { tab } | Pending::BoardCharts { tab } => {
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    if let Some(b) = t.board.as_mut() {
                        b.stale = Some(e.clone());
                    }
                }
                self.log_push("error", e);
            }
            Pending::BoardSaved { .. } => {
                // The engine refuses a board that is wrong and says WHICH tile.
                // It goes to the toast AND to the log, because the toast
                // expires and this is the sentence that explains the refusal.
                self.toast(e.clone(), true);
                self.log_push("error", e);
            }
            Pending::Connect { name, .. } => {
                self.status = format!("could not connect to {name}");
                self.toast(format!("{name}: {e}"), true);
            }
            Pending::Metrics { conn } => {
                // The panel shows the refusal where the numbers would be. A
                // managed service withholding its statistics views is a fact
                // about that server, not a malfunction here.
                self.metrics.clear();
                self.metrics_conn = Some(conn);
                self.metrics_error = Some(e);
                self.metrics_at = Some(Instant::now());
                self.metrics_inflight = false;
            }
            Pending::RowPlan { tab, .. } | Pending::RowApply { tab } => {
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    t.pending_write = None;
                    t.editing = None;
                    t.editing_doc = None;
                }
                // A refused write is the most important thing on the screen: it
                // is both the reason nothing happened and, usually, the reason
                // it should not have.
                self.toast(e, true);
            }
            // A failed stage is the engine naming the layer that is wrong, so it
            // goes back to the window beside the button that asked.
            Pending::ClassifyTab { tab, .. } => {
                // Could not check: that is not permission to run. The tab says
                // so where the person is looking, rather than in a log nobody
                // reads.
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    t.error = Some(format!("could not check what this statement does: {e}"));
                    t.state = RunState::Failed;
                }
                self.toast(e, true);
            }
            Pending::Rename { .. } => {
                // A refused rename stops here: nothing was saved, nothing was
                // removed, and the window still holds the typing.
                if let Some(h) = self.form_window.clone() {
                    let _ = h.update(cx, |form, _, cx| f_save_failed(form, e.clone(), cx));
                }
                self.toast(e, true);
            }
            Pending::FormSave { .. } => {
                // The window is still open, which is the point: the refusal
                // goes into it, beside the fields that still hold the typing.
                if let Some(h) = self.form_window.clone() {
                    let _ = h.update(cx, |form, _, cx| f_save_failed(form, e.clone(), cx));
                }
                self.toast(e, true);
            }
            Pending::FormTest { stage, form } => {
                let _ = form.update(cx, |f, cx| f.test_answer(stage, Err(e), cx));
            }
            Pending::DiagramColumns { tab, table, .. } => {
                // One table that cannot be read is one box missing, not a
                // diagram that never finishes loading.
                if let Some(d) = self
                    .tabs
                    .iter_mut()
                    .find(|t| t.id == tab)
                    .and_then(|t| t.diagram.as_mut())
                {
                    d.waiting = d.waiting.saturating_sub(1);
                }
                self.log_push("warn", format!("{table}: {e}"));
            }
            Pending::WalletForForm { form, .. } => {
                let _ = form.update(cx, |f, cx| f.wallet_refused(&e, cx));
            }
            Pending::WalletStatus => {
                // NOT REACHABLE is a fact about this machine, not a failure to
                // report as an error: a machine with no wallet is a normal
                // machine, and the page says what to do about it.
                self.wallet = crate::settings::Wallet {
                    reachable: false,
                    why: Some(e.clone()),
                    ..Default::default()
                };
                self.poke_settings(cx);
            }
            Pending::WalletDid { .. } => {
                self.wallet_said = Some(e.clone());
                self.poke_settings(cx);
            }
            Pending::VaultPut { field, form, .. } => {
                // The field is LEFT as it was, holding the value: a form that
                // had switched to the wallet while the wallet refused it would
                // be a form pointing at a secret that is not there.
                let _ = form.update(cx, |f, cx| f.keyring_refused(&field, &e, cx));
            }
            // A classification that failed is NOT permission to run: the answer
            // was "I do not know", and the whole point is to ask first.
            Pending::Classify { statement, .. } => self.log_push("error", format!("could not check whether this is destructive, so it was not run: {statement} — {e}"),
            ),
            _ => self.log_push("error", e),
        }
    }

    // ── actions ──────────────────────────────────────────────────────────────

    fn connect(&mut self, name: &str) {
        let Some(c) = self.saved.iter().find(|c| c.name == name).cloned() else { return };
        let mut spec = match c.spec {
            Value::Object(m) => m,
            _ => serde_json::Map::new(),
        };
        spec.insert("driver".into(), json!(c.driver.clone()));
        // The SAVED name goes with the spec so the engine's audit log can say
        // which connection a statement ran on. The engine does not use it to
        // connect; without it the log names the driver and leaves the name
        // empty, which reads as a gap rather than as a wrong answer.
        spec.insert("name".into(), json!(c.name.clone()));
        self.status = format!("connecting to {name}…");
        self.ask(
            Pending::Connect { name: c.name.clone(), driver: c.driver.clone() },
            "conn.connect",
            Value::Object(spec),
        );
    }

    /// May the window close?
    ///
    /// NO while something is still running, and the question goes up instead —
    /// closing the window ends every statement under it, which is a way to
    /// abandon a write by reaching for the corner of a title bar. Answering
    /// "disconnect anyway" and pressing the corner again closes it.
    ///
    /// This is the only moment gpui lets a client say no: `on_app_quit` runs
    /// when the decision has already been taken.
    pub fn may_close(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> bool {
        let busy: Vec<String> = self
            .tabs
            .iter()
            .filter(|t| t.state == RunState::Running)
            .map(|t| t.title.clone())
            .collect();
        if busy.is_empty() {
            return true;
        }
        // The card names a CONNECTION, so it is the one the running tabs belong
        // to — whichever that is, stopping its statements is the thing being
        // offered.
        let conn = self
            .tabs
            .iter()
            .find(|t| t.state == RunState::Running)
            .map(|t| t.conn_name.clone())
            .unwrap_or_default();
        self.confirm_disconnect = Some((conn, busy));
        cx.notify();
        false
    }

    /// Close a connection — ASKING first if something of its own is still
    /// running.
    ///
    /// A disconnect used to go straight out. The engine drops the connection,
    /// which kills the statement under it, so a click meant to tidy up could
    /// end a write halfway: one of those three things is what somebody wanted
    /// and the window had no way to find out which.
    fn disconnect(&mut self, name: &str) {
        let busy: Vec<String> = self
            .tabs
            .iter()
            .filter(|t| t.conn_name == name && t.state == RunState::Running)
            .map(|t| t.title.clone())
            .collect();
        if !busy.is_empty() {
            self.confirm_disconnect = Some((name.to_string(), busy));
            return;
        }
        self.disconnect_now(name);
    }

    fn disconnect_now(&mut self, name: &str) {
        let Some(live) = self.live(name) else { return };
        let (conn_id, name) = (live.conn_id, live.name.clone());
        self.ask(
            Pending::Disconnect { name },
            "conn.disconnect",
            json!({ "conn_id": conn_id }),
        );
    }

    /// Stop whatever this connection is running, and stay connected.
    fn cancel_running_on(&mut self, name: &str) {
        let calls: Vec<u64> = self
            .tabs
            .iter()
            .filter(|t| t.conn_name == name && t.state == RunState::Running)
            .filter_map(|t| t.call_id)
            .collect();
        for call_id in calls {
            self.ask(Pending::Ignore("cancel"), "query.cancel", json!({ "call_id": call_id }));
        }
    }

    /// Open a tab on an object and RUN it. This is the whole point of the
    /// client: the rows appear on a click, with no statement typed and none
    /// invented here — `browse_for` is the driver's own template.
    fn open_object(
        &mut self,
        conn_name: &str,
        name: &str,
        schema: Option<&str>,
        kind: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(live) = self.live(conn_name) else { return };
        // ALREADY OPEN? Then go to it. Clicking a table four times made four
        // tabs of it, and three of them held a result nobody had re-run.
        if let Some(at) = crate::workspace::find_tab_for(&self.tabs, conn_name, name, schema) {
            self.go_tab_at(at, cx);
            return;
        }
        let driver = live.driver.clone();
        let meta = self.meta(&driver).cloned();
        let template = meta
            .as_ref()
            .map(|m| m.browse_for(kind).to_string())
            .unwrap_or_default();
        if template.is_empty() {
            self.log_push("warn", format!("the {driver} driver declares no browse statement (engine older than protocol 3)"),
            );
            return;
        }
        let title = match schema.filter(|s| !s.is_empty()) {
            Some(s) => format!("{s}.{name}"),
            None => name.to_string(),
        };
        let id = self.next_tab;
        self.next_tab += 1;
        let mut tab = Tab::new(id, conn_name.to_string(), driver, title, meta.as_ref());
        tab.object = Some((name.to_string(), schema.map(str::to_string)));
        tab.kind = kind.to_string();
        // The browse template wins over the structured form for the first run:
        // a click asks to SEE the object, and the form is for narrowing it.
        tab.sql = lode_proto::render_template(&template, name, schema, PAGE, &[]);
        let statement = tab.sql.clone();
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        self.make_inputs(id, meta.as_ref(), &statement, cx);
        // What the object IS, asked once per tab. The identifying key comes
        // from here and nowhere else — without it a row cannot be addressed,
        // and a client that guessed a key from the columns it happened to get
        // back is a client that writes the wrong row.
        let objref = json!({ "name": name, "schema": schema });
        if let Some(conn_id) = self.live(conn_name).map(|l| l.conn_id) {
            self.ask(
                Pending::Columns { tab: id },
                "schema.columns",
                json!({ "conn_id": conn_id, "object": objref }),
            );
            if meta.as_ref().map_or(false, |m| m.caps.indexes) {
                self.ask(
                    Pending::Indexes { tab: id },
                    "schema.indexes",
                    json!({ "conn_id": conn_id, "object": objref }),
                );
            }
            if meta.as_ref().map_or(false, |m| m.caps.ddl) {
                self.ask(
                    Pending::Ddl { tab: id },
                    "schema.ddl",
                    json!({ "conn_id": conn_id, "object": objref }),
                );
            }
        }
        self.run_tab(id, cx);
        self.remember();
    }

    /// Build the query bar for a tab: the driver's declared fields where it has
    /// them, a statement box where it does not. Created once per tab, because an
    /// entity made during a render would be made again every frame.
    fn make_inputs(
        &mut self,
        tab_id: u64,
        meta: Option<&DriverMeta>,
        statement: &str,
        cx: &mut Context<Self>,
    ) {
        let colors = input_colors(&self.theme);
        let structured = meta.map(|m| m.is_structured()).unwrap_or(false);
        for f in meta.map(|m| m.browse_form.clone()).unwrap_or_default() {
            let (ph, def) = (f.placeholder.clone(), f.default.clone());
            let input = cx.new(|cx| {
                let mut i = TextInput::new(cx, &ph, colors);
                if !def.is_empty() {
                    i.set_text(def.clone(), cx);
                }
                i
            });
            self.inputs.insert((tab_id, format!("browse:{}", f.key)), input);
        }
        if structured {
            for f in &meta.unwrap().query_form {
                let (ph, default) = (f.placeholder.clone(), f.default.clone());
                let input = cx.new(|cx| {
                    let mut i = TextInput::new(cx, ph, colors);
                    i.set_text(default, cx);
                    i
                });
                self.subscribe_run(&input, tab_id, cx);
                self.inputs.insert((tab_id, f.key.clone()), input);
            }
        } else {
            self.make_editor(tab_id, meta.map(|m| m.hint.as_str()), statement, cx);
        }
    }

    /// Give a tab a MULTI-LINE statement editor.
    ///
    /// One place, because there are two ways a tab gets one — the tree opening
    /// an object and a statement run by name — and when they were two pieces of
    /// code one of them got the editor and the other kept a one-line field, so
    /// half the tabs had no statement box drawn at all.
    fn make_editor(
        &mut self,
        tab_id: u64,
        hint: Option<&str>,
        statement: &str,
        cx: &mut Context<Self>,
    ) {
        // The language, from the driver's own HINT. Where it names none this
        // draws in one ink rather than guessing: a SQL palette over something
        // that is not SQL is a lie that reads as a bug.
        let hint_lower = hint.unwrap_or_default().to_ascii_lowercase();
        let flavour = if hint_lower.contains("sql") {
            crate::editor_el::Flavour::Sql
        } else if hint_lower.contains("json") || hint_lower.contains("mongo") {
            crate::editor_el::Flavour::Json
        } else {
            crate::editor_el::Flavour::Plain
        };
        let (theme, scale, font) = (self.theme.clone(), self.scale, self.font_family.clone());
        let colors = input_colors(&self.theme);
        let text = statement.to_string();
        let ed = cx.new(|cx| {
            crate::editor_el::Editor::new(&text, flavour, colors, theme, scale, font, cx)
        });
        cx.subscribe(&ed, move |this, ed, ev: &crate::editor_el::EditorEvent, cx| {
            match ev {
                // The draft is kept in the TAB, because the session keeps the
                // tab: typing and then closing the window must not lose it.
                crate::editor_el::EditorEvent::Changed => {
                    let text = ed.read(cx).text();
                    if let Some(tb) = this.tabs.iter_mut().find(|t| t.id == tab_id) {
                        tb.sql = text;
                    }
                    this.remember();
                }
                crate::editor_el::EditorEvent::Run => {
                    this.sync_tab_from_inputs(tab_id, cx);
                    this.run_tab(tab_id, cx);
                }
                crate::editor_el::EditorEvent::RunNewTab => {
                    this.run_in_new_tab(tab_id, cx);
                }
                // Escape in the editor with nothing of its own in front: the
                // keyboard comes back to the window, where the grid's keys are.
                crate::editor_el::EditorEvent::Escaped => {
                    this.focus_back = true;
                }
                // The editor asks what the word under its cursor could be; the
                // schema is here, so the answer is.
                crate::editor_el::EditorEvent::WordAt(word) => {
                    let list = this.complete_word(tab_id, word, cx);
                    let word = word.clone();
                    ed.update(cx, |e, cx| e.set_candidates(&word, list, cx));
                }
            }
            cx.notify();
        })
        .detach();
        self.editors.insert(tab_id, ed);
    }

    /// Open or shut a table's insides, asking for them the first time only.
    ///
    /// On EXPAND, not on connect. He has thirty-nine collections, and asking
    /// for the fields and the indexes of every one when a connection opens
    /// would be seventy-eight requests before anything has been looked at.
    fn toggle_inside(
        &mut self,
        key: &str,
        conn: &str,
        name: &str,
        schema: Option<&str>,
        kind: &str,
    ) {
        if self.open_nodes.contains(key) {
            self.open_nodes.remove(key);
            return;
        }
        self.open_nodes.insert(key.to_string());
        if !self.node_asked.insert(key.to_string()) {
            return;
        }
        let Some(conn_id) = self.live(conn).map(|l| l.conn_id) else { return };
        let objref = json!({ "name": name, "schema": schema });
        self.ask(
            Pending::NodeColumns { key: key.to_string() },
            "schema.columns",
            json!({ "conn_id": conn_id, "object": objref }),
        );
        // Only when the driver says it can. Asking a driver that cannot is a
        // refusal in the log for something nobody requested.
        let has = self
            .live(conn)
            .and_then(|l| self.meta(&l.driver))
            .map_or(false, |m| m.caps.indexes);
        if has {
            self.ask(
                Pending::NodeIndexes { key: key.to_string() },
                "schema.indexes",
                json!({ "conn_id": conn_id, "object": objref }),
            );
        } else {
            self.node_indexes.insert(key.to_string(), Vec::new());
        }
        // A driver that declares no column types has only the documents to go
        // on, so a small sample is read — once, on expand, and remembered.
        let declares = self
            .live(conn)
            .and_then(|l| self.meta(&l.driver))
            .map_or(true, |m| m.is_structured() || m.caps.sql);
        if !declares {
            let Some(meta) = self.live(conn).and_then(|l| self.meta(&l.driver)) else { return };
            let sql = lode_proto::render_full(
                meta.browse_for(kind),
                name,
                schema,
                NODE_SAMPLE,
                &[],
                &[],
                "",
            );
            self.ask(
                Pending::NodeSample { key: key.to_string() },
                "query.execute",
                json!({ "conn_id": conn_id, "statement": sql }),
            );
        }
    }

    /// Put a name where text is being written.
    ///
    /// Clicking a field in the schema tree inserts its NAME into the active
    /// tab's statement, rather than opening a panel about it. The details — the
    /// type, whether it is a key — belong on the row where they can be read
    /// without a click; the name is the thing somebody is about to type, and it
    /// is the one thing a click can save them. It is also what clicking a saved
    /// query or a history line already does: it puts text where text goes.
    fn insert_into_editor(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else {
            self.toast(format!("{name} — no tab to put it in"), true);
            return;
        };
        let tab_id = tab.id;
        // The free-text statement field. A structured driver has named boxes
        // instead, and guessing which of them a column name belongs in would be
        // a guess about somebody's query.
        let Some(ed) = self.editors.get(&tab_id).cloned() else {
            self.toast(format!("{name} — this tab has no statement to add to"), true);
            return;
        };
        let add = name.to_string();
        ed.update(cx, |e, cx| {
            // AT THE CURSOR, not at the end. The field could only be appended
            // to, so a column clicked while the cursor sat in the middle of a
            // SELECT list arrived after the FROM.
            let before = e.doc.text_before_cursor();
            let sep = match before.chars().last() {
                None | Some(' ') | Some('(') | Some(',') | Some('\n') => "",
                _ => " ",
            };
            e.doc.insert(&format!("{sep}{add}"));
            cx.notify();
        });
        let text = ed.read(cx).text();
        if let Some(tb) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            tb.sql = text;
        }
        cx.notify();
    }

    /// Enter in any field of a tab's bar runs that tab.
    fn subscribe_run(&self, input: &Entity<TextInput>, tab_id: u64, cx: &mut Context<Self>) {
        cx.subscribe(input, move |this, _input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Submit) {
                this.sync_tab_from_inputs(tab_id, cx);
                this.run_tab(tab_id, cx);
            }
            cx.notify();
        })
        .detach();
    }

    /// Copy what was typed into the tab, then rebuild its statement. For a
    /// structured driver the statement is assembled from the engine's own
    /// template; for a typed one it IS what was typed.
    fn sync_tab_from_inputs(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        let driver = self.tabs[idx].driver.clone();
        let meta = self.meta(&driver).cloned();
        let structured = meta.as_ref().map(|m| m.is_structured()).unwrap_or(false);
        if structured {
            let keys: Vec<String> = meta
                .as_ref()
                .unwrap()
                .query_form
                .iter()
                .map(|f| f.key.clone())
                .collect();
            for k in keys {
                if let Some(i) = self.inputs.get(&(tab_id, k.clone())) {
                    let v = i.read(cx).text().to_string();
                    self.tabs[idx].fields.insert(k, v);
                }
            }
            self.tabs[idx].sql = self.tabs[idx].statement(meta.as_ref(), PAGE);
        } else if let Some(ed) = self.editors.get(&tab_id).cloned() {
            let typed = ed.read(cx).text();
            // A browse with narrowing fields: read them, and rewrite the box
            // ONLY if nobody has typed in it since we last filled it.
            let browse_keys: Vec<String> = meta
                .as_ref()
                .map(|m| m.browse_form.iter().map(|f| f.key.clone()).collect())
                .unwrap_or_default();
            let object = self.tabs[idx].object.clone();
            if let (Some(m), Some((name, schema)), false) =
                (meta.as_ref(), object, browse_keys.is_empty())
            {
                for k in &browse_keys {
                    if let Some(f) = self.inputs.get(&(tab_id, format!("browse:{k}"))) {
                        let v = f.read(cx).text().to_string();
                        self.tabs[idx].fields.insert(k.clone(), v);
                    }
                }
                let kind = self.tabs[idx].kind.clone();
                let fresh = lode_proto::render_browse(
                    m,
                    &kind,
                    &self.tabs[idx].fields,
                    &name,
                    schema.as_deref(),
                    PAGE,
                );
                if typed == self.tabs[idx].rendered || typed.trim().is_empty() {
                    self.tabs[idx].sql = fresh.clone();
                    self.tabs[idx].rendered = fresh.clone();
                    ed.update(cx, |e, cx| e.set_text(&fresh, cx));
                    return;
                }
            }
            self.tabs[idx].sql = typed;
        }
    }

    /// Ctrl-Shift-Enter: the same statement, in a tab of its own.
    ///
    /// Keeping the result you have while running a variant is most of what two
    /// tabs are FOR, and doing it by hand means opening a tab and retyping.
    fn run_in_new_tab(&mut self, from: u64, cx: &mut Context<Self>) {
        self.sync_tab_from_inputs(from, cx);
        let Some(src) = self.tabs.iter().find(|t| t.id == from) else { return };
        let (conn, driver) = (src.conn_name.clone(), src.driver.clone());
        let sql = self
            .editors
            .get(&from)
            .map(|e| e.read(cx).to_run())
            .unwrap_or_else(|| src.sql.clone());
        if sql.trim().is_empty() {
            return;
        }
        let title = crate::workspace::draft_title(&sql);
        let _ = driver;
        self.run_statement_titled(&conn, &title, &sql, false, cx);
    }

    /// Run a tab — **after asking the engine what the statement means.**
    ///
    /// The console has always classified first; a tab ran straight away, so the
    /// same `DROP` typed into the tab's box went through without a word. Only
    /// the engine knows what a statement does in that driver's language, so it
    /// is asked, and a named reason stops the tab the way it stops the console.
    fn run_tab(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        // A SCRIPT tab runs a script. One entry point, because the editor's
        // Run reaches here whatever the tab holds — and routing it anywhere
        // else would mean a second editor for scripts.
        if self.tabs[idx].script.is_some() {
            self.run_script(tab_id, cx);
            return;
        }
        self.tabs[idx].confirm = None;
        // **The SELECTION, if there is one.** A file of several statements is
        // only usable this way, and it is the one thing about a query editor
        // that cannot be worked around by retyping. `to_run` falls back to the
        // whole text, so a tab with nothing selected behaves as before.
        let statement = match self.editors.get(&tab_id) {
            Some(ed) => ed.read(cx).to_run(),
            None => self.tabs[idx].sql.clone(),
        };
        if statement.trim().is_empty() {
            return;
        }
        let driver = self.tabs[idx].driver.clone();
        // MORE THAN ONE statement in the box?
        //
        // Asked of the ENGINE, which knows the dialect: a semicolon inside a
        // string, a comment or a `$$` body is not a boundary, and a client
        // that split on `;` would send half a statement. An engine too old to
        // answer is not asked, and the whole text goes as one statement —
        // which is what this client did before, and what the server will
        // either accept or complain about in its own words.
        if self.hello.as_ref().is_some_and(|h| h.proto >= 21) && self.multi.is_none() {
            self.ask(
                Pending::Split { tab: tab_id },
                "query.split",
                json!({ "driver": driver, "text": statement }),
            );
            return;
        }
        self.ask(
            Pending::ClassifyTab { tab: tab_id, statement: statement.clone() },
            "query.classify",
            json!({ "driver": driver, "statement": statement }),
        );
    }

    /// Classify and run ONE statement in this tab, with no splitting.
    ///
    /// The door `run_tab` goes through once it knows there is one statement,
    /// and the door each step of a multi-statement run goes through. Separate
    /// from `run_tab` so that a split cannot ask for a split.
    fn run_one(&mut self, tab_id: u64, statement: String) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        let driver = self.tabs[idx].driver.clone();
        self.ask(
            Pending::ClassifyTab { tab: tab_id, statement: statement.clone() },
            "query.classify",
            json!({ "driver": driver, "statement": statement }),
        );
    }

    /// Run the next statement of a multi-statement run.
    ///
    /// Each in a TAB OF ITS OWN, titled `(k/N)`. One tab showing each result
    /// in turn would mean five statements and one result, which is the shape
    /// that makes somebody run the file twice to see what the third one did.
    fn multi_step(&mut self, cx: &mut Context<Self>) {
        let Some(m) = self.multi.as_mut() else { return };
        if m.at >= m.stmts.len() {
            let n = m.stmts.len();
            self.multi = None;
            self.status = format!("ran {n} statement(s)");
            cx.notify();
            return;
        }
        let (conn, title, at, n) =
            (m.conn.clone(), m.title.clone(), m.at, m.stmts.len());
        let stmt = m.stmts[at].clone();
        m.at += 1;
        let id = self.next_tab;
        self.run_statement_titled(&conn, &format!("{title} ({}/{n})", at + 1), &stmt, false, cx);
        // WHICH tab to wait for. `run_statement_titled` takes the next id, so
        // this is it — and waiting on the right one is what makes the next
        // statement start after this one rather than beside it.
        if let Some(m) = self.multi.as_mut() {
            m.waiting = Some(id);
        }
    }

    /// One statement of a multi-statement run has finished.
    ///
    /// On FAILURE the run stops. Statement three usually depends on statement
    /// two, and carrying on after a failure is how a file half-applies — the
    /// worst of the three possible outcomes, and the hardest to see.
    fn multi_done(&mut self, tab: u64, ok: bool, cx: &mut Context<Self>) {
        let Some(m) = self.multi.as_ref() else { return };
        if m.waiting != Some(tab) {
            return;
        }
        if !ok {
            let (at, n) = (m.at, m.stmts.len());
            self.multi = None;
            self.toast(format!("stopped at statement {at} of {n}"), true);
            cx.notify();
            return;
        }
        self.multi_step(cx);
    }

    /// Run a tab, saying whether the person has already been asked.
    ///
    /// The `confirm` goes to the ENGINE, which is where the policy lives. This
    /// client asks first anyway; the flag is how it reports that it did, and the
    /// engine refuses when it did not.
    fn run_tab_confirmed(&mut self, tab_id: u64, statement: &str, confirm: bool) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        let (conn_name, title) = (self.tabs[idx].conn_name.clone(), self.tabs[idx].title.clone());
        let Some(live) = self.live(&conn_name) else {
            self.log_push("warn", format!("{conn_name} is not connected"));
            return;
        };
        let conn_id = live.conn_id;
        // The statement is PASSED, not re-read from the tab: with a selection
        // the tab holds the whole text and only part of it is being run, and
        // classifying one statement and executing another is exactly the gap
        // the confirmation exists to close.
        let statement = statement.to_string();
        if statement.trim().is_empty() {
            return;
        }
        // A tab whose result is being exported does not start another: the new
        // run would take the tab's `call_id` and the old call would be let go
        // from under the export.
        if self.exporting.as_ref().map(|e| e.tab) == Some(tab_id) {
            self.toast(
                self.tr("toast.export_busy_result").to_string(),
                true,
            );
            return;
        }
        self.tabs[idx].ran = statement.clone();
        let old = self.tabs[idx].call_id.take();
        let old_running = self.tabs[idx].state == RunState::Running;
        self.tabs[idx].reset_result();

        if let Some(old) = old {
            self.let_go_of_call(old, old_running);
        }
        let task_id = self.next_task;
        self.next_task += 1;
        self.tasks.push(Task::new(task_id, format!("{conn_name} · {title}")));
        if self.tasks.len() > 100 {
            self.tasks.remove(0);
        }
        self.ask(
            Pending::Execute { tab: tab_id, task: task_id },
            "query.execute",
            json!({ "conn_id": conn_id, "statement": statement, "confirm": confirm }),
        );
    }

    /// Reopen the remembered tabs that belong to a connection that has just
    /// come back. Taken from `restore` as they are opened, so a reconnect later
    /// in the session does not open them a second time.
    fn reopen_tabs_for(&mut self, conn: &str, cx: &mut Context<Self>) {
        let mine: Vec<SessionTab> = self
            .restore
            .tabs
            .iter()
            .filter(|t| t.conn == conn)
            .cloned()
            .collect();
        self.restore.tabs.retain(|t| t.conn != conn);
        for t in mine {
            // A dashboard tab. It comes back by NAME and reloads its layout
            // from the engine rather than from the session file, so a board
            // rearranged in the editor is the board that reopens here.
            if t.kind == "dashboard" {
                self.open_board(&t.conn, &t.name, cx);
                continue;
            }
            if t.kind == "diagram" {
                self.open_diagram(&t.conn, cx);
                continue;
            }
            if t.name.is_empty() {
                // A typed tab. It comes back with its words in the box and
                // NOTHING run: a statement someone was halfway through writing
                // is not a statement they asked for, and re-running it on a
                // restart is how a client deletes a table nobody asked it to.
                let title = if t.title.is_empty() { "Draft".into() } else { t.title.clone() };
                self.open_draft(&t.conn, &title, &t.draft, cx);
                continue;
            }
            self.open_object(&t.conn, &t.name, t.schema.as_deref(), &t.kind, cx);
            if let Some(tab) = self.tabs.last_mut() {
                if !t.view.is_empty() {
                    tab.view = match t.view.as_str() {
                        "tree" => ResultView::Tree,
                        "json" => ResultView::Json,
                        "chart" => ResultView::Chart,
                        _ => ResultView::Table,
                    };
                }
                tab.sub = match t.sub.as_str() {
                    "schema" => SubTab::Schema,
                    "aggregate" => SubTab::Aggregate,
                    "builder" => SubTab::Builder,
                    _ => SubTab::Documents,
                };
                tab.detail = t.detail;
            }
        }
        if self.restore.active < self.tabs.len() {
            self.active = self.restore.active;
        }
    }

    /// Open a tab holding a statement, without running it.
    fn open_draft(&mut self, conn: &str, title: &str, sql: &str, cx: &mut Context<Self>) {
        let Some(live) = self.live(conn) else { return };
        let driver = live.driver.clone();
        let meta = self.meta(&driver).cloned();
        let id = self.next_tab;
        self.next_tab += 1;
        let mut tab = Tab::new(id, conn.to_string(), driver, title.to_string(), meta.as_ref());
        tab.sql = sql.to_string();
        self.make_inputs(id, meta.as_ref(), sql, cx);
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
    }

    /// Remember what is open. Called after anything that changes it; writing a
    /// small file on each change is cheaper than deciding when to.
    /// Say that something worth remembering changed.
    ///
    /// It does NOT write. Fourteen places call this, several of them on a
    /// keystroke or a click — paging a result, dragging the panel's edge,
    /// switching tabs — and each call serialized the whole session and wrote it
    /// to disk. The write happens from `pump`, at most once every 500 ms, so a
    /// burst of changes costs one file write instead of one per change.
    fn remember(&mut self) {
        self.session_dirty = true;
    }

    /// Write the session if it is dirty and enough time has passed.
    fn flush_session(&mut self) {
        if !self.session_dirty {
            return;
        }
        if let Some(last) = self.session_written {
            if last.elapsed() < Duration::from_millis(500) {
                return;
            }
        }
        self.session_dirty = false;
        self.session_written = Some(Instant::now());
        self.write_session();
    }

    fn write_session(&self) {
        session::save(&Session {
            connections: self.conns.iter().map(|c| c.name.clone()).collect(),
            tabs: self
                .tabs
                .iter()
                .map(|t| {
                    let (name, schema) = t.object.clone().unzip();
                    // A dashboard tab is remembered by NAME and nothing else.
                    // The layout is the engine's, and writing a copy of it here
                    // would be a second place for it to live and a second place
                    // for it to be out of date.
                    if let Some(b) = t.board.as_ref() {
                        return SessionTab {
                            conn: t.conn_name.clone(),
                            name: b.name.clone(),
                            schema: None,
                            kind: "dashboard".into(),
                            view: String::new(),
                            title: t.title.clone(),
                            draft: String::new(),
                            sub: String::new(),
                            lang: String::new(),
                            detail: None,
                        };
                    }
                    // A DIAGRAM is remembered by nothing but its kind: the
                    // picture is read from the engine's schema every time, so
                    // writing a copy of it here would be a second place for it
                    // to be out of date. Without this it came back as an empty
                    // draft tab titled after a connection, which looks like a
                    // tab somebody forgot to close.
                    if t.diagram.is_some() {
                        return SessionTab {
                            conn: t.conn_name.clone(),
                            name: String::new(),
                            schema: None,
                            kind: "diagram".into(),
                            view: String::new(),
                            title: t.title.clone(),
                            draft: String::new(),
                            sub: String::new(),
                            lang: String::new(),
                            detail: None,
                        };
                    }
                    // A SCRIPT tab, with its body: unlike a dashboard, there is
                    // nothing to reload from the engine — the text in the box is
                    // the thing, and it may never have been saved at all.
                    if let Some(sc) = t.script.as_ref() {
                        return SessionTab {
                            conn: sc.conn.clone(),
                            name: sc.name.clone(),
                            schema: None,
                            kind: "script".into(),
                            view: String::new(),
                            title: t.title.clone(),
                            draft: t.sql.clone(),
                            sub: String::new(),
                            lang: sc.lang.clone(),
                            detail: None,
                        };
                    }
                    SessionTab {
                        conn: t.conn_name.clone(),
                        name: name.unwrap_or_default(),
                        schema: schema.flatten(),
                        kind: t.kind.clone(),
                        view: t.view.label().to_lowercase(),
                        title: t.title.clone(),
                        draft: t.sql.clone(),
                        sub: t.sub.label().to_lowercase(),
                        lang: String::new(),
                        detail: t.detail,
                    }
                })
                .collect(),
            active: self.active,
            theme: Some(self.theme_name.clone()),
            json_indent: Some(self.json_indent),
            panel_hidden: Some(self.panel_hidden).filter(|x| *x),
            shut_groups: Some(self.shut_groups.iter().cloned().collect())
                .filter(|v: &Vec<String>| !v.is_empty()),
            keys: Some(self.key_over.clone()).filter(|m| !m.is_empty()),
            secrets_from_a_source: Some(self.secrets_from_a_source).filter(|x| *x),
            font: Some(self.font_family.clone()),
            // Only when it was CHOSEN. A derived one is written out by the
            // next start from whatever the text font is, and writing it here
            // would freeze it — change the text font and the icons would stay
            // behind in the font that went with the old one.
            icon_font: Some(self.icon_family.clone()).filter(|_| self.icon_font_chosen),
            // Nothing opens or closes a settings group any more — the panel
            // became a window with categories. The field stays in the file's
            // shape so a session written by an older build still parses.
            settings_open: None,
            lang: Some(self.lang.tag().into()),
            // `None` when it is the default, so a later change to the default
            // reaches anybody who has not picked a size of their own. Writing
            // the number out unconditionally is what froze everyone at the old
            // one.
            font_size: Some(self.scale.base()).filter(|v| *v != crate::metrics::DEFAULT_BASE),
            icon_size: Some(self.scale.icon_size())
                .filter(|v| *v != crate::metrics::DEFAULT_ICON),
            panel_w: self.scale.panel_set(),
            rail: match self.rail {
                Rail::Connections => "connections",
                Rail::Instance => "instance",
                Rail::History => "history",
                Rail::Audit => "audit",
                Rail::Tasks => "tasks",
                Rail::Scripts => "scripts",
            }
            .into(),
        });
    }

    fn close_tab(&mut self, id: u64) {
        if let Some(pos) = self.tabs.iter().position(|t| t.id == id) {
            if let Some(call) = self.tabs[pos].call_id {
                // A statement whose tab is gone has nobody waiting for it, and
                // it is still holding a connection on the server. Closing the
                // tab stops it.
                let running = self.tabs[pos].state == RunState::Running;
                self.let_go_of_call(call, running);
            }
            self.tabs.remove(pos);
            self.inputs.retain(|(t, _), _| *t != id);
            self.editors.remove(&id);
            if self.active >= self.tabs.len() {
                self.active = self.tabs.len().saturating_sub(1);
            }
            self.remember();
        }
    }

    /// Move the active tab's window by `pages`. The engine buffers the result,
    /// so paging backwards costs nothing and re-runs nothing.
    fn page_by(&mut self, pages: i64) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let Some(call_id) = tab.call_id else { return };
        if tab.state != RunState::Done {
            return;
        }
        let from = if pages >= 0 {
            if !tab.has_more {
                return;
            }
            tab.from + PAGE * pages as usize
        } else {
            tab.from.saturating_sub(PAGE * (-pages) as usize)
        };
        let tab_id = tab.id;
        self.ask(
            Pending::Page { tab: tab_id },
            "query.page",
            json!({ "call_id": call_id, "from": from, "n": PAGE }),
        );
    }

    /// A console line. It is NOT run yet: first the engine is asked whether it
    /// destroys anything, because only the engine knows what the statement means
    /// in that driver's language.
    fn console_submit(&mut self, line: String, _cx: &mut Context<Self>) {
        let Some(conn) = self.target_conn() else {
            self.log_push("warn", "nothing is connected".into());
            return;
        };
        let Some(live) = self.live(&conn) else { return };
        let driver = live.driver.clone();
        self.ask(
            Pending::Classify { conn, statement: line.clone() },
            "query.classify",
            json!({ "driver": driver, "statement": line }),
        );
    }

    fn run_statement(&mut self, conn: &str, statement: &str, cx: &mut Context<Self>) {
        let title: String = statement.chars().take(40).collect();
        self.run_statement_titled(conn, &title, statement, false, cx);
    }

    /// The same, for a statement the person has just been asked about and
    /// approved. The flag travels to the engine, which is what actually decides.
    fn run_statement_approved(&mut self, conn: &str, statement: &str, cx: &mut Context<Self>) {
        let title: String = statement.chars().take(40).collect();
        self.run_statement_titled(conn, &title, statement, true, cx);
    }

    /// Run a statement at a connection, as its own tab — so it gets the same
    /// grid, views, paging and task entry everything else gets.
    fn run_statement_titled(
        &mut self,
        conn: &str,
        title: &str,
        statement: &str,
        confirm: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(live) = self.live(conn) else { return };
        let driver = live.driver.clone();
        let meta = self.meta(&driver).cloned();
        let id = self.next_tab;
        self.next_tab += 1;
        let mut tab = Tab::new(id, conn.to_string(), driver, title.to_string(), meta.as_ref());
        tab.sql = statement.to_string();
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        // A console statement is free text whatever the driver is: it was typed,
        // not assembled, so the tab gets an editor rather than a form.
        let hint = meta.as_ref().map(|m| m.hint.clone()).unwrap_or_default();
        self.make_editor(id, Some(&hint), statement, cx);
        // The approval travels with the run. Without it the engine refuses a
        // destructive statement that the person has just been asked about and
        // said yes to — the console would look broken, correctly but uselessly.
        let stmt = statement.to_string();
        self.run_tab_confirmed(id, &stmt, confirm);
    }

    /// Open the connection window. Editing passes what is stored; adding passes
    /// nothing and the driver's own defaults fill the fields.
    fn open_form(&mut self, existing: Option<(String, String, Value)>, cx: &mut Context<Self>) {
        // STILL OPEN? Ask the window, not a flag.
        //
        // A window closed by the WINDOW MANAGER — the title bar's cross, a
        // keybinding, a tiling rule — never tells this side, so the handle
        // stayed set and every later click did nothing at all, for the rest
        // of the session. `update` is the question: it fails when the window
        // is gone. And when it is still there, the useful answer is not
        // silence but the window itself, brought to the front.
        // Two connection windows would fight over the same saved connection.
        if let Some(h) = self.form_window.clone() {
            if h.update(cx, |_, window, _| window.activate_window()).is_ok() {
                return;
            }
            self.form_window = None;
        }
        let drivers = self.hello.as_ref().map(|h| h.drivers.clone()).unwrap_or_default();
        let tunnel_profiles = self.profile_names("tunnel");
        let tunnel_profile_specs: std::collections::BTreeMap<String, Value> = self
            .profiles
            .get("tunnel")
            .map(|v| v.iter().map(|p| (p.name.clone(), p.spec.clone())).collect())
            .unwrap_or_default();
        let proxy_profiles = self.profile_names("proxy");
        // The saved scripts a hook can name. Asked for on the way in, so a
        // script saved since the last window is offered by this one.
        let scripts = self.script_names.clone();
        if let Some((n, _, _)) = &existing {
            self.ask(
                Pending::ScriptNames,
                "store.scripts.list",
                json!({ "conn": n }),
            );
        }
        let aws_profiles = self.aws_profiles.clone();
        // Asked on the way in, so a profile added to the file since the last
        // window is offered by this one.
        self.ask(Pending::AwsProfiles, "access.list", json!({}));
        // Asked again on the way in, so a window opened right after one was
        // saved elsewhere still lists it.
        self.ask_profiles();
        let me = cx.entity().downgrade();
        let title = match &existing {
            Some((_, d, _)) => format!("lode — Edit {d} connection"),
            None => "lode — New connection".to_string(),
        };
        let look = self.look();
        // PUSHED, like everything else this window is given: it cannot read the
        // workspace while the workspace is drawing it. See the guardrail test.
        let proto = self.hello.as_ref().map_or(0, |h| h.proto);
        let secrets_from_a_source = self.secrets_from_a_source;
        let (w, h) = self.scale.window(crate::metrics::Window::Connection);
        let bounds = Bounds::centered(None, size(px(w), px(h)), cx);
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |_window, cx| {
                cx.new(|cx| {
                    ConnectionForm::new(
                        me,
                        look,
                        proto,
                        secrets_from_a_source,
                        drivers,
                        tunnel_profiles,
                        tunnel_profile_specs,
                        proxy_profiles,
                        scripts,
                        aws_profiles,
                        existing,
                        cx,
                    )
                })
            },
        );
        match opened {
            Ok(h) => self.form_window = Some(h),
            Err(e) => self.log_push("error", format!("could not open the window: {e}")),
        }
    }

    /// Open the window for ONE saved tunnel, new or existing.
    ///
    /// Its own window: a profile is a host, a port, a user, a method and a key,
    /// and the connection window would make somebody fill in a driver and a
    /// database the profile has no use for. That is why "save over the same
    /// name" was never editing — it was re-creating.
    pub fn open_profile(
        &mut self,
        kind: &'static str,
        existing: Option<(String, Value)>,
        cx: &mut Context<Self>,
    ) {
        // STILL OPEN? Ask the window, not a flag.
        //
        // A window closed by the WINDOW MANAGER — the title bar's cross, a
        // keybinding, a tiling rule — never tells this side, so the handle
        // stayed set and every later click did nothing at all, for the rest
        // of the session. `update` is the question: it fails when the window
        // is gone. And when it is still there, the useful answer is not
        // silence but the window itself, brought to the front.
        if let Some(h) = self.profile_window.clone() {
            if h.update(cx, |_, window, _| window.activate_window()).is_ok() {
                return;
            }
            self.profile_window = None;
        }
        // Who depends on it, asked BEFORE the window opens, so the window can
        // say so before anything is changed rather than after.
        if let Some((name, _)) = &existing {
            self.ask(
                Pending::ProfileUsers { name: name.clone() },
                "store.profiles.users",
                json!({ "kind": kind, "name": name }),
            );
        }
        let users = existing
            .as_ref()
            .map(|(n, _)| self.profile_users.get(n).cloned().unwrap_or_default())
            .unwrap_or_default();
        let me = cx.entity().downgrade();
        let title = match &existing {
            Some((n, _)) => format!("lode — {kind} {n}"),
            None => format!("lode — New {kind}"),
        };
        let look = self.look();
        let (w, h) = self.scale.window(crate::metrics::Window::Profile);
        let bounds = Bounds::centered(None, size(px(w), px(h)), cx);
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions { title: Some(title.into()), ..Default::default() }),
                ..Default::default()
            },
            |_window, cx| {
                cx.new(|cx| {
                    crate::profile::ProfileForm::new(me, look, kind, existing, users, cx)
                })
            },
        );
        match opened {
            Ok(h) => self.profile_window = Some(h),
            Err(e) => self.log_push("error", format!("could not open the window: {e}")),
        }
    }

    /// Open the settings WINDOW.
    ///
    /// Everything it needs is handed over, so the window has no engine of its
    /// own — the same arrangement as the connection and tunnel windows.
    pub fn open_settings(&mut self, cx: &mut Context<Self>) {
        // STILL OPEN? Ask the window, not a flag.
        //
        // A window closed by the WINDOW MANAGER — the title bar's cross, a
        // keybinding, a tiling rule — never tells this side, so the handle
        // stayed set and every later click did nothing at all, for the rest
        // of the session. `update` is the question: it fails when the window
        // is gone. And when it is still there, the useful answer is not
        // silence but the window itself, brought to the front.
        if let Some(h) = self.settings_window.clone() {
            if h.update(cx, |_, window, _| window.activate_window()).is_ok() {
                return;
            }
            self.settings_window = None;
        }
        self.ask_profiles();
        // What the wallet is, asked when the window that shows it opens —
        // and it STARTS the agent if none is running, which is the one call
        // that turns "no wallet" into "a locked wallet" on a fresh machine.
        self.ask_wallet();
        let drivers = self.hello.as_ref().map(|h| h.drivers.clone()).unwrap_or_default();
        let prof = |kind: &str| -> Vec<ProfileRow> {
            self.profiles.get(kind).cloned().unwrap_or_default()
        };
        let about: Vec<(String, String)> = self
            .hello
            .as_ref()
            .map(|h| {
                vec![
                    ("Protocol".into(), h.proto.to_string()),
                    ("Drivers".into(), h.drivers.len().to_string()),
                    ("Theme".into(), self.theme_name.clone()),
                    ("Themes found".into(), self.themes.len().to_string()),
                    ("Text font".into(), self.font_family.clone()),
                    ("Icon font".into(), self.icon_family.clone()),
                ]
            })
            .unwrap_or_default();
        let me = cx.entity().downgrade();
        let (tun, prx) = (prof("tunnel"), prof("proxy"));
        let look = self.look();
        // Taken HERE rather than read by the window as it draws: `open_window`
        // draws once before it returns, and that draw happens inside this
        // listener's update of the workspace — where reading the workspace is a
        // panic. See `settings::Appearance`.
        let look_now = self.appearance();
        let facts = self.facts();
        // Both cost a round trip and neither is wanted until somebody looks at
        // the page that reports it — so they are asked for HERE, when the
        // window opens, rather than at startup.
        if self.hello.as_ref().map_or(false, |h| h.proto >= 11) {
            self.ask(Pending::AccessList, "access.list", json!({}));
        }
        if self.hello.as_ref().map_or(false, |h| h.proto >= 12) {
            self.ask(Pending::Approvals, "approvals.list", json!({}));
        }
        let users: std::collections::BTreeMap<String, Vec<String>> = self
            .profile_users
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        // Derived: at a large text size a window of 900×620 held half a page
        // and put its own Close button off the bottom edge.
        let (w, h) = self.scale.window(crate::metrics::Window::Settings);
        let bounds = Bounds::centered(None, size(px(w), px(h)), cx);
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("lode — Settings".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |_window, cx| {
                cx.new(|cx| {
                    crate::settings::SettingsWindow::new(
                        me, look, drivers, tun, prx, about, look_now, users, facts, cx,
                    )
                })
            },
        );
        match opened {
            Ok(h) => self.settings_window = Some(h),
            Err(e) => self.log_push("error", format!("could not open the window: {e}")),
        }
    }

    /// Drop the settings handle without touching the window: the window is
    /// closing itself and is mid-update.
    pub fn forget_settings(&mut self, cx: &mut Context<Self>) {
        self.settings_window = None;
        cx.notify();
    }

    pub fn close_settings(&mut self, cx: &mut Context<Self>) {
        if let Some(h) = self.settings_window.take() {
            let _ = h.update(cx, |_, window, _| window.remove_window());
        }
        cx.notify();
    }

    /// Close the profile window FROM OUTSIDE it — the workspace asking it to
    /// go, which is how a save closes it.
    ///
    /// A window may not do this to ITSELF: `h.update` on the window that is
    /// already being updated is the re-entrant update gpui refuses, and the
    /// `let _ =` on the result meant Cancel silently did nothing. A window
    /// closing itself calls `window.remove_window()` on its own `&mut Window`
    /// and then `forget_profile` so the handle does not outlive it.
    pub fn close_profile(&mut self, cx: &mut Context<Self>) {
        if let Some(h) = self.profile_window.take() {
            let _ = h.update(cx, |_, window, _| window.remove_window());
        }
        cx.notify();
    }

    /// Drop the handle without touching the window: the window is closing
    /// itself and is mid-update, so anything that reached into it would be
    /// refused.
    pub fn forget_profile(&mut self, cx: &mut Context<Self>) {
        self.profile_window = None;
        cx.notify();
    }

    pub fn forget_form(&mut self, cx: &mut Context<Self>) {
        self.form_window = None;
        cx.notify();
    }

    pub fn close_form(&mut self, cx: &mut Context<Self>) {
        if let Some(h) = self.form_window.take() {
            let _ = h.update(cx, |_, window, _| window.remove_window());
        }
        cx.notify();
    }

    /// Run one `conn.test` stage for the connection window and send the answer
    /// back to it. The engine's message goes across untouched.
    pub fn form_test(
        &mut self,
        stage: &'static str,
        spec: Value,
        form: WeakEntity<ConnectionForm>,
        _cx: &mut Context<Self>,
    ) {
        self.ask(
            Pending::FormTest { stage, form },
            "conn.test",
            json!({ "stage": stage, "spec": spec }),
        );
    }

    /// Move a secret the connection window is holding into the wallet.
    ///
    /// The value goes out on the engine's stdin, which is the same path a
    /// literal credential already takes on `conn.connect` — it does not touch
    /// the store on the way, and the engine does not keep it.
    pub fn vault_put(
        &mut self,
        field: String,
        name: String,
        value: String,
        form: WeakEntity<ConnectionForm>,
    ) {
        self.ask(
            Pending::VaultPut { field, name: name.clone(), form },
            "vault.put",
            json!({ "name": name, "value": value }),
        );
    }

    /// Ask for the saved tunnel and proxy profiles.
    pub fn ask_profiles(&mut self) {
        for kind in ["tunnel", "proxy"] {
            self.ask(
                Pending::Profiles { kind },
                "store.profiles.list",
                json!({ "kind": kind }),
            );
        }
    }

    /// Store one, under a name. Saving over a name replaces it, which is how a
    /// profile is edited: one bastion, one entry, changed in one place.
    pub fn save_profile(&mut self, kind: &'static str, name: String, spec: Value) {
        self.ask(
            Pending::ProfileSaved { kind },
            "store.profiles.save",
            json!({ "kind": kind, "name": name, "spec": spec }),
        );
    }

    pub fn remove_profile(&mut self, kind: &'static str, name: &str) {
        self.ask(
            Pending::ProfileRemoved { kind, name: name.to_string() },
            "store.profiles.remove",
            json!({ "kind": kind, "name": name }),
        );
    }

    /// The names a connection window can choose from.
    pub fn profile_names(&self, kind: &str) -> Vec<String> {
        self.profiles
            .get(kind)
            .map(|v| v.iter().map(|p| p.name.clone()).collect())
            .unwrap_or_default()
    }

    pub fn form_save(
        &mut self,
        name: String,
        driver: String,
        spec: Value,
        renamed_from: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let rename_from = renamed_from.filter(|o| *o != name);
        // **An engine that can rename, renames.** Saved queries, charts,
        // dashboards and scripts are scoped to the connection's NAME: a save
        // under the new name followed by a delete of the old one leaves all of
        // them pointing at a name nothing answers to. `store.connections.rename`
        // (protocol 15) moves them in one transaction; the save that follows
        // writes the edited spec onto the renamed row.
        let engine_renames = self.hello.as_ref().map_or(false, |h| h.proto >= 15);
        if let (true, Some(old)) = (engine_renames, rename_from.clone()) {
            self.ask(
                Pending::Rename { to: name.clone(), driver: driver.clone(), spec: spec.clone() },
                "store.connections.rename",
                json!({ "from": old, "to": name }),
            );
            return;
        }
        // Older engine: a save under the new name and a removal of the old, but
        // SEQUENTIAL, not parallel. Fired together, a refused save left the old
        // name removed and the new one never written — a connection deleted by
        // pressing Save.
        self.ask(
            Pending::FormSave { rename_from },
            "store.connections.save",
            json!({ "name": name, "driver": driver, "spec": spec }),
        );
        // NOT closed here. The window closes when the ENGINE says the
        // connection is stored — see `Pending::FormSave`. Closing on the way out
        // of this function closes it whether the save worked or not, and a
        // window that vanishes on a failed save takes the typing with it.
        //
        // The repaint IS needed: the status line already says the save is in
        // flight, and nothing else this frame asks for one.
        cx.notify();
    }

    /// Save the active tab's statement under its title, for this connection.
    /// The engine owns saved queries, so one saved here appears in the editor.
    /// Ask what to call it. The save itself is `save_query_as`.
    fn save_query(&mut self, cx: &mut Context<Self>) {
        self.ask_for_name(NameFor::Query, cx);
    }

    /// Put up the naming row, with what the tab is called as the suggestion.
    fn ask_for_name(&mut self, what: NameFor, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        if tab.sql.trim().is_empty() && tab.fields.is_empty() {
            self.toast(self.tr("toast.nothing_to_save").to_string(), true);
            return;
        }
        let suggestion = tab.title.clone();
        self.naming = Some(what);
        self.save_name.update(cx, |i, cx| i.set_text(suggestion, cx));
        cx.notify();
    }

    /// The name came back from the row.
    fn named(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(what) = self.naming.take() else { return };
        // A FOLDER may be empty — that is how a connection comes out of one.
        // A query or a chart may not: the name is how it is found again.
        if name.is_empty() && !matches!(what, NameFor::Folder(_)) {
            let whose = what.what();
            self.naming = Some(what);
            self.toast(format!("a {whose} needs a name"), true);
            return;
        }
        match what {
            NameFor::Query => self.save_query_as(name, cx),
            NameFor::Chart => self.save_chart_as(name, cx),
            NameFor::Folder(conn) => self.file_connection(&conn, &name),
            NameFor::Script(tab) => self.name_script(tab, name, cx),
        }
    }

    /// File a saved connection in a folder, or take it out of one.
    ///
    /// The spec goes back UNCHANGED, read from what is stored: this is a save
    /// of the folder, and re-deriving the spec from a window that is not open
    /// would be a save of something nobody edited.
    fn file_connection(&mut self, conn: &str, folder: &str) {
        let Some(c) = self.saved.iter().find(|c| c.name == conn) else { return };
        let (name, driver, spec) = (c.name.clone(), c.driver.clone(), c.spec.clone());
        let group = if folder.trim().is_empty() {
            // `null`, which the engine reads as "take it out" — and which it
            // tells apart from a save that says nothing. See `present_or_absent`
            // in the engine.
            Value::Null
        } else {
            Value::String(folder.trim().to_string())
        };
        self.ask(
            Pending::Connections,
            "store.connections.save",
            json!({ "name": name, "driver": driver, "spec": spec, "group": group }),
        );
        self.ask(Pending::Connections, "store.connections.list", json!({}));
    }

    fn save_query_as(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let conn = tab.conn_name.clone();
        let id = tab.id;
        self.sync_tab_from_inputs(id, cx);
        let Some(tab) = self.tabs.iter().find(|t| t.id == id) else { return };
        let sql = tab.sql.clone();
        if sql.trim().is_empty() {
            return;
        }
        self.ask(
            Pending::SavedQueries { conn: conn.clone() },
            "store.queries.save",
            json!({ "conn": conn, "name": name, "sql": sql }),
        );
        // The save answers `{saved:true}`, not a list, so ask for the list.
        self.ask(
            Pending::SavedQueries { conn: conn.clone() },
            "store.queries.list",
            json!({ "conn": conn }),
        );
        self.status = format!("saved query: {name}");
        self.toast(format!("saved query: {name}"), false);
    }

    /// Open a statement in its own tab on a connection — used by the history
    /// list and by a saved query.
    fn open_sql(&mut self, conn: &str, title: &str, sql: &str, cx: &mut Context<Self>) {
        if self.live(conn).is_none() {
            // A click that does nothing at all reads as a broken list, so this
            // one says why in the corner as well as in the log.
            self.toast(format!("{conn} is not connected"), true);
            return;
        }
        // **It LOADS, it does not run.** A click in the history ran the
        // statement straight away, which for a history of writes means a click
        // in a list repeats a write — and for a slow read it means waiting for
        // something somebody only wanted to look at. The statement goes into
        // the editor, where it can be read, changed, and run with ctrl-enter.
        //
        // Into the tab IN FRONT when it belongs to this connection and holds
        // nothing that would be lost; a tab of its own otherwise.
        let here = self
            .tabs
            .get(self.active)
            .filter(|t| t.conn_name == conn && t.board.is_none() && t.object.is_none())
            .map(|t| t.id);
        match here.and_then(|id| self.editors.get(&id).cloned().map(|e| (id, e))) {
            Some((id, ed)) => {
                let text = sql.to_string();
                ed.update(cx, |e, cx| e.set_text(&text, cx));
                if let Some(tb) = self.tabs.iter_mut().find(|t| t.id == id) {
                    tb.sql = sql.to_string();
                    tb.title = title.to_string();
                }
                self.status = format!("loaded: {title}");
                self.remember();
                cx.notify();
            }
            None => self.open_draft_with(conn, title, sql, cx),
        }
    }

    /// A tab of its own, holding a statement and NOT running it.
    fn open_draft_with(&mut self, conn: &str, title: &str, sql: &str, cx: &mut Context<Self>) {
        let Some(live) = self.live(conn) else { return };
        let driver = live.driver.clone();
        let meta = self.meta(&driver).cloned();
        let id = self.next_tab;
        self.next_tab += 1;
        let mut tab = Tab::new(id, conn.to_string(), driver, title.to_string(), meta.as_ref());
        tab.sql = sql.to_string();
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        let hint = meta.as_ref().map(|m| m.hint.clone()).unwrap_or_default();
        self.make_editor(id, Some(&hint), sql, cx);
        crate::workspace::mru_touch(&mut self.mru, id);
        self.remember();
        cx.notify();
    }

    /// Write what the grid holds. What is written is what is LOADED, and the row
    /// says so — an export that quietly paged the whole table in the background
    /// is a different feature with a different cost.
    fn write_export(&mut self, cx: &mut Context<Self>) {
        let path = self.export_path.read(cx).text().trim().to_string();
        if path.is_empty() {
            return;
        }
        let fmt = self.export_format;
        let msg = match self.tabs.get(self.active) {
            Some(t) if !t.rows.is_empty() => {
                match export::write(std::path::Path::new(&path), &t.columns, &t.rows, fmt) {
                    Ok(n) => format!("wrote {n} row(s) to {path}"),
                    Err(e) => format!("could not write {path}: {e}"),
                }
            }
            _ => "nothing loaded to export".to_string(),
        };
        self.status = msg;
    }

    /// What the word under a tab's cursor could become.
    ///
    /// The names come from the OPEN connection's tree and from the fields the
    /// engine has already answered for — never from a guess about what a
    /// database might contain. Where a collection's fields have not been asked
    /// for yet, it offers nothing for that name rather than offering the
    /// keywords as if they were its columns.
    fn complete_word(&mut self, tab_id: u64, word: &str, cx: &mut Context<Self>) -> Vec<String> {
        let _ = cx;
        if word.is_empty() {
            return Vec::new();
        }
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else { return Vec::new() };
        let conn = tab.conn_name.clone();
        let Some(live) = self.live(&conn) else { return Vec::new() };
        // Every name in the tree, at every depth: a schema's tables are two
        // levels down and are exactly what somebody is typing towards.
        let mut objects: Vec<String> = Vec::new();
        collect_names(&live.nodes, &mut objects);
        // And the columns of whatever has been looked inside. The key the
        // fields are stored under is `conn/kind/name`, so the NAME is its last
        // part — which is the word a statement uses.
        let columns: Vec<(String, Vec<String>)> = self
            .node_fields
            .iter()
            .filter(|(k, _)| k.starts_with(&format!("{conn}/")))
            .filter_map(|(k, cols)| {
                let name = k.rsplit('/').next()?.to_string();
                Some((name, cols.iter().map(|c| c.name.clone()).collect()))
            })
            .collect();
        let schema = crate::workspace::Schema { objects: &objects, columns: &columns };
        // The language's own words, from the same list the highlighter uses —
        // one dictionary, so a word that is coloured as a keyword is a word
        // that can be completed to.
        let keywords = crate::editor::KEYWORDS;
        crate::workspace::completions(word, &schema, keywords)
    }

    /// Write the WHOLE result to the chosen file, a page at a time.
    ///
    /// Not one call: a table of two million rows would want itself in memory
    /// twice — once as rows, once as text — to produce a file written in one go
    /// at the end. The file is opened now, each page is written as it arrives,
    /// and the task row in the drawer says how far it has got.
    ///
    /// It reads the SAME call the grid is showing, so nothing is run twice and
    /// the file matches what is on screen. The engine buffers the call's rows,
    /// which is what makes that possible.
    fn start_export_all(&mut self, cx: &mut Context<Self>) {
        let path = self.export_path.read(cx).text().trim().to_string();
        if path.is_empty() {
            self.toast(self.tr("toast.name_file").to_string(), true);
            return;
        }
        if self.exporting.is_some() {
            self.toast(self.tr("toast.export_busy").to_string(), true);
            return;
        }
        let Some(tab) = self.tabs.get(self.active) else { return };
        let Some(call_id) = tab.call_id else {
            self.toast(self.tr("toast.run_first").to_string(), true);
            return;
        };
        let (tab_id, columns, total) = (tab.id, tab.columns.clone(), tab.total);
        let writer = match crate::export::Streaming::new(
            std::path::Path::new(&path),
            &columns,
            self.export_format,
        ) {
            Ok(w) => w,
            Err(e) => {
                self.toast(format!("could not open {path}: {e}"), true);
                return;
            }
        };
        let task = self.next_task;
        self.next_task += 1;
        self.tasks.push(Task::new(task, format!("export \u{2192} {path}")));
        self.exporting = Some(Exporting { tab: tab_id, call_id, task, at: 0, writer, total });
        // The first page. Each answer asks for the next, which is the loop.
        self.ask(
            Pending::ExportPage,
            "query.page",
            json!({ "call_id": call_id, "from": 0, "n": PAGE }),
        );
        self.drawer = Some(Drawer::Tasks);
    }

    /// One page has arrived: write it and ask for the next, or finish.
    fn export_page(&mut self, page: lode_proto::Page, cx: &mut Context<Self>) {
        let Some(mut job) = self.exporting.take() else { return };
        let got = page.rows.len();
        if let Err(e) = job.writer.push(&page.rows) {
            let n = job.writer.written();
            self.finish_export_task(job.task, Some(format!("after {n} row(s): {e}")));
            self.toast(format!("the export failed: {e}"), true);
            return;
        }
        job.at += got;
        // The engine says `has_more`; the row count is the belt and braces. A
        // page of nothing would otherwise loop for ever against an engine that
        // answered `has_more` wrongly.
        let more = page.has_more && got > 0;
        if !more {
            let path = job.writer.path().display().to_string();
            match job.writer.finish() {
                Ok(n) => {
                    self.finish_export_task(job.task, None);
                    self.status = format!("wrote {n} row(s) to {path}");
                    self.toast(format!("wrote {n} row(s)"), false);
                }
                Err(e) => {
                    self.finish_export_task(job.task, Some(e.to_string()));
                    self.toast(format!("the export could not be closed: {e}"), true);
                }
            }
            cx.notify();
            return;
        }
        let (call_id, from) = (job.call_id, job.at);
        // The task row counts up, which is the only sign a long export is
        // alive at all.
        let label = match job.total {
            Some(total) => format!("export {} of {total}", job.at),
            None => format!("export {} row(s)", job.at),
        };
        if let Some(t) = self.tasks.iter_mut().find(|t| t.id == job.task) {
            t.label = label;
        }
        self.exporting = Some(job);
        self.ask(
            Pending::ExportPage,
            "query.page",
            json!({ "call_id": call_id, "from": from, "n": PAGE }),
        );
        cx.notify();
    }

    fn finish_export_task(&mut self, task: u64, error: Option<String>) {
        if let Some(t) = self.tasks.iter_mut().find(|t| t.id == task) {
            let d = t.duration();
            t.finish(d, error);
        }
    }

    /// Order the loaded page by a column; clicking the same one again reverses
    /// it. The page, not the result — see `sort_rows`.
    fn sort_by(&mut self, tab_id: u64, col: usize) {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) else { return };
        let ascending = match tab.sort {
            Some((c, asc)) if c == col => !asc,
            _ => true,
        };
        crate::workspace::sort_rows(&mut tab.rows, col, ascending);
        tab.sort = Some((col, ascending));
        tab.selected = None;
    }

    // ── keyboard ────────────────────────────────────────────────────────────

    /// Move the highlighted row, and keep it inside the rows that are loaded.
    /// `by` of 0 means "go to the end".
    fn move_row(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        if tab.rows.is_empty() {
            return;
        }
        let last = tab.rows.len() - 1;
        let now = tab.selected.unwrap_or(0) as isize;
        tab.selected = Some(match by {
            isize::MAX => last,
            isize::MIN => 0,
            d => (now + d).clamp(0, last as isize) as usize,
        });
        // A detail panel that is open follows the cursor — it is showing "the
        // row", not "that row".
        if tab.detail.is_some() {
            tab.detail = tab.selected;
        }
        let want = tab.selected;
        // And the list follows it. CENTRED rather than merely "in view": a row
        // scrolled to the bottom edge gives no sight of what comes next, and
        // the next thing is what somebody moving the cursor is looking for.
        if let Some(i) = want {
            self.grid_rows.scroll_to_item(i, gpui::ScrollStrategy::Center);
        }
        cx.notify();
    }

    /// A DRAFT tab: the connection in front, nothing typed yet.
    ///
    /// The only way to get an empty tab before this was to run something and
    /// then clear the box, which is a strange way to start.
    fn new_draft_tab(&mut self, cx: &mut Context<Self>) {
        let Some(conn) = self.target_conn() else {
            self.toast(self.tr("toast.nothing_connected").to_string(), true);
            return;
        };
        let Some(live) = self.live(&conn) else { return };
        let driver = live.driver.clone();
        let meta = self.meta(&driver).cloned();
        let id = self.next_tab;
        self.next_tab += 1;
        let tab = Tab::new(id, conn, driver, "Draft".to_string(), meta.as_ref());
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        let hint = meta.as_ref().map(|m| m.hint.clone()).unwrap_or_default();
        self.make_editor(id, Some(&hint), "", cx);
        crate::workspace::mru_touch(&mut self.mru, id);
        self.remember();
        cx.notify();
    }

    /// Open the schema as a picture.
    ///
    /// The tables come from the tree, which the engine has already answered;
    /// the columns and the references of each are asked for one at a time and
    /// the picture is drawn as they arrive. A blank panel for the length of
    /// twenty round trips looks broken, and the first few boxes are already
    /// worth looking at.
    fn open_diagram(&mut self, conn: &str, cx: &mut Context<Self>) {
        let Some(live) = self.live(conn) else {
            self.toast(format!("{conn} is not connected"), true);
            return;
        };
        // Every TABLE in the tree, at any depth: a schema's tables are under
        // the schema and a database's are under the database, and a diagram of
        // "whatever happens to be at the top level" would be empty on
        // PostgreSQL.
        let mut names: Vec<(String, Option<String>)> = Vec::new();
        let mut stack: Vec<&Node> = live.nodes.iter().collect();
        while let Some(n) = stack.pop() {
            if matches!(n.kind.as_str(), "table" | "collection") {
                names.push((n.name.clone(), n.schema.clone()));
            }
            stack.extend(n.children.iter());
        }
        names.sort();
        names.dedup();
        if names.is_empty() {
            self.toast(self.tr("toast.nothing_to_draw").to_string(), true);
            return;
        }
        let total = names.len();
        names.truncate(crate::workspace::DIAGRAM_MAX);
        let driver = live.driver.clone();
        let conn_id = live.conn_id;
        let meta = self.meta(&driver).cloned();
        let id = self.next_tab;
        self.next_tab += 1;
        let mut tab =
            Tab::new(id, conn.to_string(), driver, format!("{conn} \u{2014} schema"), meta.as_ref());
        tab.diagram = Some(crate::workspace::Diagram {
            tables: Vec::new(),
            waiting: names.len(),
            total,
            zoom: 1.0,
            drag: None,
        });
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        for (name, schema) in names {
            self.ask(
                Pending::DiagramColumns { tab: id, table: name.clone(), schema: schema.clone() },
                "schema.columns",
                json!({ "conn_id": conn_id, "object": { "name": name, "schema": schema } }),
            );
        }
        crate::workspace::mru_touch(&mut self.mru, id);
        self.remember();
        cx.notify();
    }

    /// A new, unsaved script. Bash, because it is the one interpreter that is
    /// always there.
    fn new_script_tab(&mut self, cx: &mut Context<Self>) {
        self.open_script_tab(String::new(), "bash".into(), String::new(), String::new(), cx);
    }

    /// Open a script in a tab of its own.
    ///
    /// A script tab needs no connection, unlike every other tab: a script is
    /// the person's own program and the engine runs it whether or not anything
    /// is connected. It is FILED under the connection it belongs to, though, so
    /// `conn` comes from the script and not from what happens to be live — a
    /// global script opened from one connection's panel is still global, and
    /// saving it back under that connection would quietly make a second copy.
    fn open_script_tab(
        &mut self,
        name: String,
        lang: String,
        conn: String,
        body: String,
        cx: &mut Context<Self>,
    ) {
        // Already open: the same script in two tabs is two editors over one
        // saved name, and the second save silently loses the first.
        if let Some(at) = self.tabs.iter().position(|t| {
            t.script.as_ref().is_some_and(|sc| !sc.name.is_empty() && sc.name == name)
        }) {
            self.go_tab_at(at, cx);
            return;
        }
        let id = self.next_tab;
        self.next_tab += 1;
        let title = if name.is_empty() { "script".to_string() } else { name.clone() };
        let mut tab = Tab::new(id, conn.clone(), String::new(), title, None);
        tab.sql = body.clone();
        tab.script = Some(crate::workspace::Script {
            name,
            lang,
            conn,
            ..Default::default()
        });
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        // The SAME editor a statement gets — one editor, so the undo, the
        // selection and the keys are one piece of code. Two creation paths is
        // how half the tabs ended up without a statement box.
        self.make_editor(id, Some("shell"), &body, cx);
        crate::workspace::mru_touch(&mut self.mru, id);
        self.remember();
        cx.notify();
    }

    /// Run the script this tab holds.
    ///
    /// The BODY as it stands in the editor, never the saved name, even when the
    /// script has one: somebody pressing Run after typing means the text in
    /// front of them, and running the saved copy instead would be running
    /// something they can see is not what they wrote.
    fn run_script(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(body) = self.editors.get(&tab_id).map(|e| e.read(cx).text()) else { return };
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) else { return };
        let Some(sc) = tab.script.as_mut() else { return };
        if body.trim().is_empty() {
            return;
        }
        if sc.run_id.is_some() {
            // Already running. A second run would give this tab two streams of
            // output and one place to show them.
            return;
        }
        let (lang, conn) = (sc.lang.clone(), sc.conn.clone());
        sc.out.clear();
        sc.ended = None;
        self.ask(
            Pending::ScriptRun { tab: tab_id },
            "script.run",
            json!({ "conn": conn, "body": body, "lang": lang }),
        );
        self.status = "running a script\u{2026}".into();
        cx.notify();
    }

    /// Stop a running script.
    fn cancel_script(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else { return };
        let Some(run_id) = tab.script.as_ref().and_then(|sc| sc.run_id) else { return };
        self.ask(Pending::Ignore("script.cancel"), "script.cancel", json!({ "run_id": run_id }));
        cx.notify();
    }

    /// Save the script in this tab, asking for a name if it has none.
    fn save_script(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(body) = self.editors.get(&tab_id).map(|e| e.read(cx).text()) else { return };
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else { return };
        let Some(sc) = tab.script.clone() else { return };
        if sc.name.trim().is_empty() {
            // The naming row, as a saved query uses it.
            self.naming = Some(NameFor::Script(tab_id));
            self.save_name.update(cx, |i, cx| i.set_text(String::new(), cx));
            cx.notify();
            return;
        }
        self.ask(
            Pending::ScriptSaved { tab: tab_id, name: sc.name.clone() },
            "store.scripts.save",
            json!({ "conn": sc.conn, "name": sc.name, "lang": sc.lang, "body": body }),
        );
    }

    /// The name came back from the row: this script is called that from now on.
    fn name_script(&mut self, tab_id: u64, name: String, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            if let Some(sc) = tab.script.as_mut() {
                sc.name = name.clone();
            }
            tab.title = name;
        }
        self.save_script(tab_id, cx);
    }

    fn go_tab_at(&mut self, at: usize, cx: &mut Context<Self>) {
        if at < self.tabs.len() {
            self.active = at;
            let id = self.tabs[at].id;
            crate::workspace::mru_touch(&mut self.mru, id);
            self.remember();
            cx.notify();
        }
    }

    fn go_tab_id(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(at) = self.tabs.iter().position(|t| t.id == id) {
            self.go_tab_at(at, cx);
        }
    }

    fn go_rail(&mut self, rail: Rail, cx: &mut Context<Self>) {
        // The SCRIPTS are the store's and change behind this window's back —
        // the Neovim client saves them too. Asked for when the panel is opened
        // rather than kept warm: a list nobody is looking at does not need to
        // be right.
        if rail == Rail::Scripts {
            let conn = self.target_conn().unwrap_or_default();
            self.ask(Pending::ScriptNames, "store.scripts.list", json!({ "conn": conn }));
        }
        self.rail = rail;
        self.panel_hidden = false;
        if rail == Rail::Audit && self.audit.is_empty() {
            self.ask(Pending::Audit, "store.audit.list", json!({ "limit": 300 }));
        }
        if rail == Rail::Tasks {
            self.log_unread = 0;
        }
        self.remember();
        cx.notify();
    }

    fn step_tab(&mut self, by: isize, cx: &mut Context<Self>) {
        if self.tabs.is_empty() {
            return;
        }
        let n = self.tabs.len() as isize;
        self.active = (((self.active as isize + by) % n + n) % n) as usize;
        if let Some(t) = self.tabs.get(self.active) {
            let id = t.id;
            crate::workspace::mru_touch(&mut self.mru, id);
        }
        self.remember();
        cx.notify();
    }

    // ── toasts ──────────────────────────────────────────────────────────────

    /// Say something briefly in the corner. It goes to the console log too —
    /// a toast expires, and an error that only ever appeared in one is an error
    /// nobody can go back and read.
    fn toast(&mut self, text: impl Into<String>, bad: bool) {
        let text = text.into();
        self.log_push(if bad { "error" } else { "info" }, text.clone());
        let id = self.next_toast;
        self.next_toast += 1;
        self.toasts.push(Toast { id, text, bad, born: Instant::now() });
    }

    // ── the palette ─────────────────────────────────────────────────────────

    /// Everything the palette can reach, before filtering.
    ///
    /// It is built fresh each time it is drawn, from the state as it is: there
    /// is no registry to forget to update, so a connection opened a second ago
    /// is in here, and one that was deleted is not.
    fn palette_items(&self) -> Vec<PaletteItem> {
        let mut out = Vec::new();
        for s in &self.saved {
            let live = self.live(&s.name).is_some();
            out.push(PaletteItem {
                label: format!("{} {}", if live { "Go to" } else { "Connect" }, s.name),
                hint: s.driver.clone(),
                act: PaletteAct::Connect(s.name.clone()),
            });
        }
        for c in &self.conns {
            for q in &c.queries {
                out.push(PaletteItem {
                    label: format!("Query: {}", q.name),
                    hint: c.name.clone(),
                    act: PaletteAct::SavedQuery {
                        conn: c.name.clone(),
                        sql: q.sql.clone(),
                        name: q.name.clone(),
                    },
                });
            }
            for n in &c.nodes {
                Self::palette_nodes(&c.name, n, None, &mut out);
            }
        }
        for h in self.history.iter().take(40) {
            let one: String = h.statement.replace('\n', " ").chars().take(60).collect();
            out.push(PaletteItem {
                label: format!("History: {one}"),
                hint: h.conn.clone().unwrap_or_default(),
                act: PaletteAct::HistoryItem {
                    conn: h.conn.clone().unwrap_or_default(),
                    sql: h.statement.clone(),
                },
            });
        }
        for (i, tb) in self.tabs.iter().enumerate() {
            out.push(PaletteItem {
                label: format!("Tab: {}", tb.title),
                hint: format!("{} · {}", tb.conn_name, i + 1),
                act: PaletteAct::GoTab(tb.id),
            });
        }
        for v in [ResultView::Tree, ResultView::Table, ResultView::Json, ResultView::Chart] {
            out.push(PaletteItem {
                label: format!("{} {}", self.lang.tr("palette.view_as"), self.lang.tr(v.key())),
                hint: "result".into(),
                act: PaletteAct::View(v),
            });
        }
        for r in [
            Rail::Connections,
            Rail::Instance,
            Rail::History,
            Rail::Audit,
            Rail::Tasks,
            Rail::Scripts,
        ] {
            // The KEY where there is one. The palette is where a keystroke is
            // learned: a row that says "panel" teaches nothing, and the whole
            // point of showing a shortcut here is that next time nobody opens
            // the palette at all.
            let hint = match r {
                Rail::Audit => "ctrl-shift-a",
                Rail::Tasks => "ctrl-shift-t",
                _ => "panel",
            };
            out.push(PaletteItem {
                label: format!("{} {}", self.lang.tr("panel.look_again").split(' ').next().unwrap_or("Show"), self.lang.tr(r.key())),
                hint: hint.into(),
                act: PaletteAct::Rail(r),
            });
        }
        out.push(PaletteItem { label: "Scroll the grid left".into(), hint: "shift-h".into(), act: PaletteAct::ScrollGrid(1.0) });
        out.push(PaletteItem { label: "Scroll the grid right".into(), hint: "shift-l".into(), act: PaletteAct::ScrollGrid(-1.0) });
        out.push(PaletteItem { label: "Run this tab".into(), hint: "r / f5".into(), act: PaletteAct::RunActive });
        out.push(PaletteItem { label: "Copy this cell".into(), hint: "ctrl-c".into(), act: PaletteAct::CopyCell });
        out.push(PaletteItem { label: "Copy this row".into(), hint: "ctrl-shift-c".into(), act: PaletteAct::CopyRow });
        out.push(PaletteItem { label: "Copy the loaded rows".into(), hint: "y".into(), act: PaletteAct::CopyPage });
        out.push(PaletteItem { label: "New tab".into(), hint: "ctrl-t".into(), act: PaletteAct::NewTab });
        out.push(PaletteItem { label: "Close this tab".into(), hint: "ctrl-w".into(), act: PaletteAct::CloseTab });
        out.push(PaletteItem { label: "The tab before this".into(), hint: "ctrl-tab".into(), act: PaletteAct::LastTab });
        out.push(PaletteItem { label: "Hide the panel".into(), hint: "ctrl-shift-b".into(), act: PaletteAct::TogglePanel });
        out.push(PaletteItem { label: "Settings".into(), hint: "ctrl-,".into(), act: PaletteAct::OpenSettings });
        out.push(PaletteItem { label: "Next page of rows".into(), hint: "]".into(), act: PaletteAct::Page(1) });
        out.push(PaletteItem { label: "Previous page of rows".into(), hint: "[".into(), act: PaletteAct::Page(-1) });
        out.push(PaletteItem { label: "Export loaded rows".into(), hint: "ctrl-e".into(), act: PaletteAct::ToggleExport });
        out.push(PaletteItem { label: "Save this query".into(), hint: "result".into(), act: PaletteAct::SaveQuery });
        out.push(PaletteItem { label: "Toggle console".into(), hint: "window".into(), act: PaletteAct::ToggleConsole });
        out.push(PaletteItem { label: "New connection".into(), hint: "ctrl-shift-n".into(), act: PaletteAct::NewConnection });
        out.push(PaletteItem { label: "New tunnel profile".into(), hint: "window".into(), act: PaletteAct::NewProfile });
        for p in self.profiles.get("tunnel").into_iter().flatten() {
            out.push(PaletteItem {
                label: format!("Edit tunnel: {}", p.name),
                hint: "window".into(),
                act: PaletteAct::EditProfile(p.name.clone()),
            });
        }
        // One per saved connection, so the settings can be reached by typing
        // the connection's name — the pencil in the list is easy to miss.
        for c in &self.saved {
            out.push(PaletteItem {
                label: format!("Edit connection: {}", c.name),
                hint: "window".into(),
                act: PaletteAct::EditConnection(c.name.clone()),
            });
        }
        out
    }

    fn palette_nodes(conn: &str, node: &Node, schema: Option<&str>, out: &mut Vec<PaletteItem>) {
        let here = if node.kind == "schema" || node.kind == "database" {
            Some(node.name.as_str())
        } else {
            schema
        };
        if !matches!(node.kind.as_str(), "schema" | "database" | "folder" | "group") {
            out.push(PaletteItem {
                label: format!("Open {}", node.name),
                hint: format!("{conn} · {}", node.kind),
                act: PaletteAct::Open {
                    conn: conn.to_string(),
                    object: node.name.clone(),
                    schema: here.map(|s| s.to_string()),
                    kind: node.kind.clone(),
                },
            });
        }
        for c in &node.children {
            Self::palette_nodes(conn, c, here, out);
        }
    }

    /// The items that match what has been typed, best first.
    fn palette_matches(&self, cx: &gpui::App) -> Vec<(usize, PaletteItem)> {
        let needle = self.palette_input.read(cx).text().to_string();
        let mut scored: Vec<(i32, usize, PaletteItem)> = self
            .palette_items()
            .into_iter()
            .enumerate()
            .filter_map(|(i, it)| {
                let s = fuzzy_score(&it.label, &needle)
                    .or_else(|| fuzzy_score(&it.hint, &needle).map(|s| s + 50))?;
                Some((s, i, it))
            })
            .collect();
        scored.sort_by_key(|(s, i, _)| (*s, *i));
        scored.into_iter().take(60).map(|(_, i, it)| (i, it)).collect()
    }

    fn palette_run(&mut self, act: PaletteAct, cx: &mut Context<Self>) {
        self.palette_open = false;
        match act {
            PaletteAct::Rail(r) => {
                self.rail = r;
                // Asking for a panel by name is asking to SEE it: folded away,
                // the row would have done nothing at all.
                self.panel_hidden = false;
                if r == Rail::Tasks {
                    self.log_unread = 0;
                }
                if r == Rail::History && self.history.is_empty() {
                    self.ask(Pending::History, "store.history.list", json!({ "limit": 200 }));
                }
                if r == Rail::Audit && self.audit.is_empty() {
                    self.ask(Pending::Audit, "store.audit.list", json!({ "limit": 300 }));
                }
                self.remember();
            }
            PaletteAct::ScrollGrid(dir) => {
                self.scroll_grid(dir * self.scale.col_w());
            }
            PaletteAct::View(v) => {
                if let Some(tab) = self.tabs.get_mut(self.active) {
                    tab.view = v;
                }
            }
            PaletteAct::GoTab(id) => {
                if let Some(i) = self.tabs.iter().position(|t| t.id == id) {
                    self.active = i;
                    self.remember();
                }
            }
            PaletteAct::Connect(name) => {
                if let Some(i) = self.tabs.iter().position(|t| t.conn_name == name) {
                    self.active = i;
                } else {
                    self.connect(&name);
                }
            }
            PaletteAct::Open { conn, object, schema, kind } => {
                self.open_object(&conn, &object, schema.as_deref(), &kind, cx)
            }
            PaletteAct::SavedQuery { conn, sql, name } => self.open_sql(&conn, &name, &sql, cx),
            PaletteAct::HistoryItem { conn, sql } => {
                let title: String = sql.chars().take(40).collect();
                self.open_sql(&conn, &title, &sql, cx);
            }
            PaletteAct::RunActive => {
                if let Some(id) = self.tabs.get(self.active).map(|t| t.id) {
                    self.run_tab(id, cx);
                }
            }
            PaletteAct::ToggleExport => self.export_open = !self.export_open,
            PaletteAct::SaveQuery => self.save_query(cx),
            PaletteAct::NewTab => self.new_draft_tab(cx),
            PaletteAct::CloseTab => {
                if let Some(t) = self.tabs.get(self.active) {
                    let id = t.id;
                    self.close_tab(id);
                }
            }
            PaletteAct::LastTab => {
                let alive: Vec<u64> = self.tabs.iter().map(|t| t.id).collect();
                let now = self.tabs.get(self.active).map(|t| t.id).unwrap_or(0);
                if let Some(to) = crate::workspace::mru_next(&self.mru, now, &alive) {
                    self.go_tab_id(to, cx);
                }
            }
            PaletteAct::TogglePanel => {
                self.panel_hidden = !self.panel_hidden;
                self.remember();
            }
            PaletteAct::OpenSettings => self.open_settings(cx),
            PaletteAct::Page(by) => self.page_by(by),
            PaletteAct::CopyCell => self.copy_cell(cx),
            PaletteAct::CopyRow => {
                let what = self
                    .tabs
                    .get(self.active)
                    .and_then(|t| t.selected.or(t.detail).map(|r| (t.id, r)));
                match what {
                    Some((id, row)) => self.copy_row_tsv(id, row, cx),
                    None => self.toast(self.tr("toast.pick_row").to_string(), true),
                }
            }
            PaletteAct::CopyPage => self.copy_page_tsv(cx),
            PaletteAct::ToggleConsole => {
                self.drawer = match self.drawer {
                    Some(Drawer::Command) => None,
                    _ => Some(Drawer::Command),
                }
            }
            PaletteAct::NewConnection => self.open_form(None, cx),
            PaletteAct::NewProfile => self.open_profile("tunnel", None, cx),
            PaletteAct::EditProfile(name) => {
                let found = self
                    .profiles
                    .get("tunnel")
                    .and_then(|v| v.iter().find(|p| p.name == name))
                    .map(|p| (p.name.clone(), p.spec.clone()));
                if let Some(found) = found {
                    self.open_profile("tunnel", Some(found), cx);
                }
            }
            PaletteAct::EditConnection(name) => {
                let found = self
                    .saved
                    .iter()
                    .find(|c| c.name == name)
                    .map(|c| (c.name.clone(), c.driver.clone(), c.spec.clone()));
                if let Some(found) = found {
                    self.open_form(Some(found), cx);
                }
            }
        }
    }

    // ── the clipboard ───────────────────────────────────────────────────────

    /// Put the selected row on the clipboard as a statement. See
    /// `copy_as_select` for why generating SQL is allowed HERE and nowhere else.
    fn copy_row(&mut self, as_insert: bool, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let Some(i) = tab.selected.or(tab.detail) else {
            self.toast(self.tr("toast.pick_row"), true);
            return;
        };
        let Some(row) = tab.rows.get(i) else { return };
        let table = tab
            .object
            .as_ref()
            .map(|(name, schema)| match schema {
                Some(s) => format!("{s}.{name}"),
                None => name.clone(),
            })
            .unwrap_or_else(|| tab.title.clone());
        let sql = if as_insert {
            copy_as_insert(&table, &tab.columns, row)
        } else {
            copy_as_select(&table, &tab.columns, row)
        };
        cx.write_to_clipboard(ClipboardItem::new_string(sql));
        self.toast(
            if as_insert { self.tr("toast.row_copied") } else { self.tr("toast.row_select") },
            false,
        );
    }

    /// Up and down through the console's history.
    ///
    /// The history is the ENGINE's, so what was typed into the editor is in it
    /// too — which is right: this is "what has been run here", not "what I
    /// typed in this box". Narrowed to the connection the console is pointed
    /// at, because a statement from another database is not a suggestion.
    fn step_console_history(&mut self, back: bool, cx: &mut Context<Self>) {
        let target = self.target_conn();
        let lines: Vec<String> = self
            .history
            .iter()
            .filter(|h| match (&target, &h.conn) {
                (Some(t), Some(c)) => c == t,
                // An engine that did not say which connection it was: shown
                // rather than hidden, because the alternative is a history that
                // looks empty.
                (_, None) => true,
                _ => false,
            })
            .map(|h| h.statement.clone())
            .collect();
        self.console_hist = crate::workspace::history_step(self.console_hist, back, lines.len());
        let text = match self.console_hist {
            Some(i) => lines.get(i).cloned().unwrap_or_default(),
            None => String::new(),
        };
        self.console.update(cx, |i, cx| i.set_text(text, cx));
        cx.notify();
    }

    /// The cell cursor sideways.
    fn step_col(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        let count = tab.grid_columns().len();
        tab.cursor_col = crate::workspace::step_col(tab.cursor_col, by, count);
        // A cell cursor with no row under it is a cursor on nothing.
        if tab.selected.is_none() && !tab.rows.is_empty() {
            tab.selected = Some(0);
        }
        cx.notify();
    }

    /// The cell the cursor is on, on the clipboard.
    ///
    /// Straight out of the page, and that is not a shortcut. The engine buffers
    /// rows WHOLE — `query.cell` exists for a client that did not keep the page
    /// it was given, and the README says so: "a cell's full value is always
    /// retrievable even when the grid truncated it". The truncation is in the
    /// DRAWING, at the column's edge; the value in hand is complete, so asking
    /// again would be a round trip for something already here.
    fn copy_cell(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let Some(row) = tab.selected.or(tab.detail) else {
            self.toast(self.tr("toast.pick_row").to_string(), true);
            return;
        };
        let cols = tab.grid_columns();
        let Some(ci) = cols.get(tab.cursor_col).map(|(i, _)| *i) else { return };
        let Some(value) = tab.rows.get(row).and_then(|r| r.get(ci)).cloned() else { return };
        let text = cell_text(&value).unwrap_or_default();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.toast(self.tr("toast.cell_copied").to_string(), false);
    }

    /// Every loaded row as tab-separated values, with the column names above.
    fn copy_page_tsv(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        if tab.rows.is_empty() {
            self.toast(self.tr("toast.nothing_to_copy").to_string(), true);
            return;
        }
        let cols: Vec<String> = tab.columns.iter().map(|c| c.name.clone()).collect();
        let text = crate::menu::page_tsv(&cols, &tab.rows);
        let n = tab.rows.len();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        // How MANY, because what is copied is what is LOADED — the same honesty
        // the export row has about itself.
        self.toast(format!("{n} loaded row(s) copied"), false);
    }

    /// One row as tab-separated values.
    ///
    /// TSV because a spreadsheet and a terminal both understand it, and because
    /// CSV would have to decide about quoting — a decision that is wrong for
    /// one of the two. See `menu::row_tsv`.
    fn copy_row_tsv(&mut self, tab_id: u64, row: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else { return };
        let Some(values) = tab.rows.get(row) else { return };
        let cols: Vec<String> = tab.columns.iter().map(|c| c.name.clone()).collect();
        let text = crate::menu::row_tsv(&cols, values);
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.toast(self.tr("toast.row_copied").to_string(), false);
    }

    // ── saved charts ────────────────────────────────────────────────────────

    /// Open a saved chart: its statement in a tab, shown as a chart, measuring
    /// the column it was saved measuring.
    ///
    /// The measure is matched BY NAME once the result arrives, in `on_result` —
    /// if the statement has changed and that column is gone, the chart falls
    /// back to the first measurement rather than drawing a different column
    /// under the old name.
    fn open_chart(
        &mut self,
        conn: &str,
        name: &str,
        sql: &str,
        measure: &str,
        kind: &str,
        cx: &mut Context<Self>,
    ) {
        if self.live(conn).is_none() {
            self.toast(format!("{conn} is not connected"), true);
            return;
        }
        self.run_statement_titled(conn, name, sql, false, cx);
        if let Some(tab) = self.tabs.last_mut() {
            tab.view = ResultView::Chart;
            tab.chart_measure = Some(measure.to_string());
            // A kind this build cannot draw opens as bars rather than failing
            // — see `chart::Kind::from_key`.
            tab.chart_kind = crate::chart::Kind::from_key(kind);
        }
    }

    // ── dashboards ───────────────────────────────────────────────────────────

    fn pane_mut(&mut self, tab: u64, tile: usize) -> Option<&mut Pane> {
        self.tabs
            .iter_mut()
            .find(|t| t.id == tab)?
            .board
            .as_mut()
            .map(|b| b.panes.entry(tile).or_default())
    }

    fn board_mut(&mut self, tab: u64) -> Option<&mut Board> {
        self.tabs.iter_mut().find(|t| t.id == tab)?.board.as_mut()
    }

    /// Put a new tile at the bottom of the board.
    ///
    /// A chart tile takes the FIRST saved chart that is not already on the
    /// board — a tile that opens naming nothing is a tile that fails the
    /// engine's check the moment anybody presses Save, and the point of the
    /// check is to be told early, not to be told at the end.
    fn board_add(&mut self, tab: u64, kind: TileKind) {
        let Some(b) = self.board_mut(tab) else { return };
        match kind {
            TileKind::Chart => {
                let used: Vec<String> = b.dash.tiles.iter().map(|t| t.chart.clone()).collect();
                let pick = b
                    .charts
                    .iter()
                    .find(|c| !used.contains(&c.name))
                    .or_else(|| b.charts.first())
                    .map(|c| c.name.clone());
                match pick {
                    Some(name) => b.push(TileKind::Chart, &name, "", 6, 4),
                    None => {
                        // Nothing to put on it, said plainly rather than by
                        // adding an empty square.
                        self.toast(
                            self.tr("toast.no_charts"),
                            true,
                        );
                        return;
                    }
                }
            }
            TileKind::Divider => b.push(TileKind::Divider, "", "", 12, 1),
            TileKind::Text => b.push(TileKind::Text, "", "", 12, 1),
        }
        self.run_board(tab);
    }

    fn board_drag_start(&mut self, tab: u64, tile: usize, mode: DragMode, pos: (f32, f32)) {
        let Some(b) = self.board_mut(tab) else { return };
        let Some(t) = b.dash.tiles.get(tile) else { return };
        let start = (t.x, t.y, t.w, t.h);
        b.selected = Some(tile);
        b.drag = Some(board::Drag { tile, mode, from: pos, start });
        self.dragging = Some(tab);
    }

    /// Where the drag has got to. Called from the root on every mouse move,
    /// because the pointer leaves the tile's own square long before the drag is
    /// over.
    fn board_drag_to(&mut self, pos: (f32, f32)) {
        let Some(tab) = self.dragging else { return };
        let (cw, rh, gap, cols) = {
            let Some(b) = self.tabs.iter().find(|t| t.id == tab).and_then(|t| t.board.as_ref()) else {
                return;
            };
            let cols = b.columns.max(1);
            (
                board::cell_w(self.canvas_w, cols, 0.0),
                self.scale.base() * 4.0,
                0.0f32,
                cols,
            )
        };
        let Some(b) = self.board_mut(tab) else { return };
        let Some(d) = b.drag.as_ref() else { return };
        let (tile, start, from, mode) = (d.tile, d.start, d.from, d.mode);
        let delta = (pos.0 - from.0, pos.1 - from.1);
        let candidate = match mode {
            DragMode::Move => {
                let (x, y) = board::moved(start, delta, cw, rh, gap, cols);
                (x, y, start.2, start.3)
            }
            DragMode::Resize => {
                let (w, h) = board::resized(start, delta, cw, rh, gap, cols);
                (start.0, start.1, w, h)
            }
        };
        // A drop that would overlap is simply NOT TAKEN: the engine refuses an
        // overlapping board, and a client that asks it to store one is a client
        // that loses somebody's arrangement at the last step.
        if board::collides(&b.dash.tiles, tile, candidate) {
            return;
        }
        if let Some(t) = b.dash.tiles.get_mut(tile) {
            if (t.x, t.y, t.w, t.h) != candidate {
                t.x = candidate.0;
                t.y = candidate.1;
                t.w = candidate.2;
                t.h = candidate.3;
                b.dirty = true;
            }
        }
    }

    /// Read the three time boxes into the board and run it again.
    fn board_apply_time(&mut self, tab: u64, cx: &mut Context<Self>) {
        let col = self.board_time_col.read(cx).text().trim().to_string();
        let from = self.board_time_from.read(cx).text().trim().to_string();
        let to = self.board_time_to.read(cx).text().trim().to_string();
        if col.is_empty() || from.is_empty() || to.is_empty() {
            self.toast(self.tr("toast.time_range"), true);
            return;
        }
        if let Some(b) = self.board_mut(tab) {
            b.dash.time = Some(TimeRange { column: col, from, to });
            b.dirty = true;
        }
        // The ENGINE decides whether those are timestamps. Saving is how it is
        // asked — the answer comes back canonicalised, or refused with a reason.
        self.save_board(tab, cx);
        self.run_board(tab);
        cx.notify();
    }

    /// Reopen the remembered SCRIPT tabs.
    ///
    /// Not through `reopen_tabs_for`, which waits for a connection to come
    /// back: a script needs no connection, and a global one belongs to none —
    /// waiting for a connection that is never made would mean a script tab that
    /// never returns. So they come back as soon as the window is running, and
    /// the body comes from the session rather than the store, because it may
    /// never have been saved.
    fn reopen_scripts(&mut self, cx: &mut Context<Self>) {
        if self.scripts_reopened {
            return;
        }
        self.scripts_reopened = true;
        let mine: Vec<SessionTab> =
            self.restore.tabs.iter().filter(|t| t.kind == "script").cloned().collect();
        self.restore.tabs.retain(|t| t.kind != "script");
        for t in mine {
            let lang = if t.lang.is_empty() { "bash".to_string() } else { t.lang.clone() };
            self.open_script_tab(t.name.clone(), lang, t.conn.clone(), t.draft.clone(), cx);
        }
    }

    /// Ask the engine what is waiting for a person's answer.
    ///
    /// Every five seconds, and ONLY while the panel that shows them is open —
    /// the queue is filled by an agent working on its own, so it has to be
    /// polled rather than waited for, and polling a database every five
    /// seconds for a panel nobody is looking at is a cost with no reader.
    ///
    /// Once at startup too, whatever panel is open: something may have been
    /// waiting since before this window started, and a queue that only appears
    /// after somebody thinks to look is a queue that holds things for days.
    fn poll_approvals(&mut self) {
        if self.engine.is_none() || self.hello.as_ref().map_or(true, |h| h.proto < 12) {
            return;
        }
        let first = self.approvals_at.is_none();
        let watching = self.rail == Rail::Audit && !self.panel_hidden;
        let due = self
            .approvals_at
            .map_or(true, |at| watching && at.elapsed() >= Duration::from_secs(5));
        if !(first || due) {
            return;
        }
        self.approvals_at = Some(Instant::now());
        self.ask(Pending::Approvals, "approvals.list", json!({ "state": "pending" }));
    }

    /// A person's answer to one. It goes to the ENGINE, which writes it in the
    /// audit log — "who let this through" is the question asked straight after
    /// "what ran".
    fn decide_approval(&mut self, id: i64, approve: bool) {
        self.ask(
            Pending::ApprovalDecided,
            "approvals.decide",
            json!({ "id": id, "approve": approve }),
        );
    }

    /// Run the board in FRONT again, if its interval has come round.
    ///
    /// Only the front one. A board left open in a background tab refreshing
    /// every ten seconds is a query every ten seconds against a database
    /// nobody is looking at — and the person paying for it is whoever runs the
    /// server.
    fn poll_board(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let tab_id = tab.id;
        let Some(b) = tab.board.as_ref() else { return };
        let Some(every) = b.refresh_every else { return };
        let due = b.refreshed_at.map_or(true, |at| at.elapsed() >= every);
        if !due {
            return;
        }
        // Not while it is still working: a board whose charts take longer than
        // the interval would queue runs on top of each other for ever.
        if b.panes.values().any(|p| p.state == RunState::Running) {
            return;
        }
        if let Some(bd) = self.board_mut(tab_id) {
            bd.refreshed_at = Some(Instant::now());
        }
        self.run_board(tab_id);
    }

    /// A time window ending NOW, from a preset.
    ///
    /// The column is still the board's own — only the driver knows which of its
    /// columns is a time, and a preset that guessed one would be guessing about
    /// somebody's schema. What the preset saves is the two timestamps, which
    /// are the part nobody should be typing.
    fn board_preset_time(&mut self, tab: u64, seconds: u64, cx: &mut Context<Self>) {
        let col = self.board_time_col.read(cx).text().trim().to_string();
        if col.is_empty() {
            self.toast(self.tr("toast.name_time_column").to_string(), true);
            return;
        }
        let (from, to) =
            crate::workspace::window_ending_now(seconds, std::time::SystemTime::now());
        self.board_time_from.update(cx, |i, cx| i.set_text(from.clone(), cx));
        self.board_time_to.update(cx, |i, cx| i.set_text(to.clone(), cx));
        if let Some(b) = self.board_mut(tab) {
            b.dash.time = Some(TimeRange { column: col, from, to });
            b.dirty = true;
        }
        self.save_board(tab, cx);
        self.run_board(tab);
        cx.notify();
    }

    /// Open a dashboard in its own tab. An empty `name` makes a new one.
    fn open_board(&mut self, conn: &str, name: &str, cx: &mut Context<Self>) {
        let driver = self
            .conns
            .iter()
            .find(|c| c.name == conn)
            .map(|c| c.driver.clone())
            .unwrap_or_default();
        let id = self.next_tab;
        self.next_tab += 1;
        let title = if name.is_empty() { "New dashboard".to_string() } else { name.to_string() };
        let mut tab = Tab::new(id, conn.to_string(), driver, title, self.meta_of(conn));
        let mut b = Board::new(name.to_string(), Dashboard::default(), None, board::COLUMNS);
        // A board with no name has never been saved, so there is nothing to
        // read and everything to arrange: it opens ready to be edited.
        b.editing = name.is_empty();
        tab.board = Some(b);
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        if name.is_empty() {
            // Still needs the charts, or there is nothing to put on it.
            let conn = conn.to_string();
            self.ask(
                Pending::BoardCharts { tab: id },
                "store.charts.list",
                json!({ "conn": conn }),
            );
        } else {
            self.ask(
                Pending::Board { tab: id },
                "store.dashboards.get",
                json!({ "conn": conn, "name": name }),
            );
        }
        self.remember();
        cx.notify();
    }

    /// Run every chart tile on a board.
    ///
    /// One call per tile, all at once: they are independent statements and the
    /// engine runs each in its own task, so waiting for one before starting the
    /// next would make a board of six charts six times slower for no reason.
    fn run_board(&mut self, tab_id: u64) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else { return };
        let Some(b) = tab.board.as_ref() else { return };
        let Some(conn_id) = self.live(&tab.conn_name).map(|l| l.conn_id) else { return };
        let meta = self.meta_of(&tab.conn_name).cloned();
        let time = b.dash.time.clone();
        let driver = tab.driver.clone();
        let mut jobs: Vec<(usize, String, TimeFit, Option<String>)> = Vec::new();
        for (i, tile) in b.dash.tiles.iter().enumerate() {
            if tile.kind != TileKind::Chart {
                continue;
            }
            match b.chart_of(tile) {
                Some(c) => {
                    let (sql, fit) = match &meta {
                        Some(m) => apply_time(&c.sql, m, time.as_ref()),
                        None => (c.sql.clone(), TimeFit::NotMarked),
                    };
                    jobs.push((i, sql, fit, None));
                }
                // The tile stays, and says what is missing. The board does not
                // silently become a board with one fewer chart.
                None => jobs.push((
                    i,
                    String::new(),
                    TimeFit::NotMarked,
                    Some(format!("the saved chart '{}' is not on this connection", tile.chart)),
                )),
            }
        }
        for (tile, sql, fit, missing) in jobs {
            // A chart that asked for a range it cannot have is NOT SENT to a
            // database. The first version stripped the marker and sent
            // `… WHERE  ORDER BY …`, and the engine answered with a syntax
            // error — a terrible way to say "you have not picked a date".
            let say = missing.clone().or_else(|| {
                if fit.runnable() {
                    None
                } else {
                    fit.note(&driver)
                }
            });
            if let Some(p) = self.pane_mut(tab_id, tile) {
                p.statement = sql.clone();
                p.fit = fit;
                p.error = say.clone();
                p.state = if say.is_some() { RunState::Failed } else { RunState::Running };
                p.rows.clear();
            }
            if say.is_some() {
                continue;
            }
            self.ask(
                Pending::BoardRun { tab: tab_id, tile },
                "query.execute",
                json!({ "conn_id": conn_id, "statement": sql }),
            );
        }
    }

    /// Hand the board to the engine, which decides whether it is a board.
    fn save_board(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else { return };
        let Some(b) = tab.board.as_ref() else { return };
        let (conn, name, dash) = (tab.conn_name.clone(), b.name.clone(), b.dash.clone());
        if name.trim().is_empty() {
            self.toast(self.tr("toast.board_needs_name"), true);
            return;
        }
        self.ask(
            Pending::BoardSaved { tab: tab_id },
            "store.dashboards.save",
            json!({ "conn": conn, "name": name, "dashboard": dash }),
        );
        cx.notify();
    }

    /// Save what the chart is showing. The statement and the measured column,
    /// under a name — kept by the ENGINE, so it is there in the editor too.
    fn save_chart(&mut self, cx: &mut Context<Self>) {
        self.ask_for_name(NameFor::Chart, cx);
    }

    fn save_chart_as(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let (conn, id) = (tab.conn_name.clone(), tab.id);
        self.sync_tab_from_inputs(id, cx);
        let Some(tab) = self.tabs.iter().find(|t| t.id == id) else { return };
        if tab.sql.trim().is_empty() {
            return;
        }
        let measure = tab
            .chart_col
            .and_then(|i| tab.columns.get(i))
            .map(|c| c.name.clone())
            .unwrap_or_default();
        let (sql, conn2) = (tab.sql.clone(), conn.clone());
        // HOW it is drawn goes with it. A chart saved as a line that reopened
        // as bars is a chart somebody has to fix every time they open it.
        let kind = tab.chart_kind.key();
        self.ask(
            Pending::SavedCharts { conn: conn.clone() },
            "store.charts.save",
            json!({
                "conn": conn,
                "name": name,
                "sql": sql,
                "measure": measure,
                "kind": kind
            }),
        );
        self.ask(
            Pending::SavedCharts { conn: conn2.clone() },
            "store.charts.list",
            json!({ "conn": conn2 }),
        );
        self.toast(format!("saved chart: {name}"), false);
    }

    // ── instance metrics ────────────────────────────────────────────────────

    /// Ask for one of the driver's live views.
    pub fn inspect(&mut self, name: &str) {
        let Some(conn) = self.metrics_conn.clone().or_else(|| self.target_conn()) else {
            self.toast(self.tr("toast.nothing_connected").to_string(), true);
            return;
        };
        let Some(conn_id) = self.live(&conn).map(|l| l.conn_id) else { return };
        self.inspecting = Some(name.to_string());
        self.inspect_error = None;
        self.ask(
            Pending::Inspect { name: name.to_string() },
            "instance.inspect",
            json!({ "conn_id": conn_id, "name": name }),
        );
    }

    /// Act on one row of a live view. TWO-STEP, like a row edit: the first ask
    /// comes back with what it would do and nothing has happened yet.
    fn act_on_row(&mut self, name: &str, key: &str, confirm: bool) {
        let Some(conn) = self.metrics_conn.clone().or_else(|| self.target_conn()) else { return };
        let Some(conn_id) = self.live(&conn).map(|l| l.conn_id) else { return };
        self.ask(
            Pending::InstanceAct { name: name.to_string(), key: key.to_string(), confirm },
            "instance.action",
            json!({ "conn_id": conn_id, "name": name, "key": key, "confirm": confirm }),
        );
    }

    /// One live view, as a table, with what can be done to a row.
    fn inspect_el(
        &self,
        panel: gpui::Div,
        name: &str,
        views: &[lode_proto::Inspector],
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let t = self.t();
        let ms = self.scale;
        if let Some(e) = &self.inspect_error {
            return panel.child(div().px_2().child(self.small(e.clone(), t.error())));
        }
        let Some((columns, rows)) = self.inspected.as_ref() else {
            return panel.child(div().px_2().child(self.small(self.tr("ui.asking"), t.muted())));
        };
        if rows.is_empty() {
            return panel.child(div().px_2().child(self.small(
                self.tr("server.quiet"),
                t.muted(),
            )));
        }
        // What acting on a row is called, and whether it is offered at all.
        let act = views.iter().find(|v| v.name == name).map(|v| v.act.clone()).unwrap_or_default();
        // THE SAME RULE as every other panel list: a tall list of rows goes in
        // a scroll container whose rows do not shrink. Added straight to the
        // panel it would be squeezed by `h_full` + `overflow_hidden`, with no
        // scroll to save it — fifty sessions in the space of five.
        let mut list = self.panel_list("inspect-list");
        for (n, row) in rows.iter().enumerate() {
            // The FIRST column is the key: every driver's view is written with
            // the identifying column first, precisely so this is not a guess.
            let key = row
                .first()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string().trim_matches('"').to_string(),
                })
                .unwrap_or_default();
            let mut card = div()
                .flex()
                .flex_col()
                .gap(px(1.0))
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(t.divider());
            for (i, col) in columns.iter().enumerate() {
                let v = row.get(i).map(crate::menu::cell_text).unwrap_or_default();
                if v.is_empty() {
                    // A blank field is not worth a line of its own in a narrow
                    // panel: eight fields of which three are empty reads as a
                    // broken view.
                    continue;
                }
                card = card.child(
                    div()
                        .flex()
                        .items_start()
                        .gap_1()
                        .child(
                            div()
                                .w(px(ms.base() * 5.5))
                                .flex_none()
                                .text_size(ms.tiny())
                                .text_color(t.muted())
                                .child(SharedString::from(col.name.clone())),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(ms.small())
                                .text_color(if i == 0 { t.accent() } else { t.fg() })
                                .child(SharedString::from(v)),
                        ),
                );
            }
            // The driver's word on THIS row. MongoDB's `currentOp` lists its
            // own housekeeping — the journal flusher, the checkpointer — and
            // those are running, so they are shown; offering to kill the
            // journal flusher is what must not happen.
            let may = self
                .inspect_acts
                .as_ref()
                .map_or(true, |a| a.iter().any(|k| *k == key));
            if !act.is_empty() && !key.is_empty() && may {
                let waiting = self.act_confirm.as_ref().filter(|(nm, k, _)| nm == name && *k == key);
                match waiting {
                    // The engine has said what it would do; now a person says
                    // yes. The REASON is the engine's sentence, because that is
                    // the thing that makes somebody stop.
                    Some((_, _, why)) => {
                        let (n1, k1) = (name.to_string(), key.clone());
                        card = card
                            .child(self.small(why.clone(), t.warning()))
                            .child(
                                div()
                                    .flex()
                                    .gap_1()
                                    .child(
                                        btn(
                                            t,
                                            ms,
                                            format!("act-yes-{n}"),
                                            act.clone(),
                                            Btn::Danger,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.act_on_row(&n1, &k1, true);
                                            this.act_confirm = None;
                                            cx.notify();
                                        })),
                                    )
                                    .child(
                                        btn(t, ms, format!("act-no-{n}"), self.tr("ui.cancel"), Btn::Quiet)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.act_confirm = None;
                                                cx.notify();
                                            })),
                                    ),
                            );
                    }
                    None => {
                        let (n2, k2) = (name.to_string(), key.clone());
                        card = card.child(
                            btn(t, ms, format!("act-{n}"), act.clone(), Btn::Quiet).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.act_on_row(&n2, &k2, false);
                                    cx.notify();
                                }),
                            ),
                        );
                    }
                }
            }
            list = list.child(card);
        }
        panel.child(list)
    }

    /// Ask the server what it is doing. One round trip, when asked.
    fn ask_metrics(&mut self) {
        // The instance being looked at, not the first one that connected.
        let Some(target) = self.target_conn() else { return };
        let Some(live) = self.live(&target) else { return };
        let (name, conn_id, driver) = (live.name.clone(), live.conn_id, live.driver.clone());
        // A driver that declares no metrics is NOT a failure.
        //
        // It was put in `metrics_error` and drawn in red, which says something
        // went wrong and might be fixable. Nothing went wrong: `caps.metrics`
        // is false for this driver and always will be, and that is a fact
        // about the driver in the same way "no indexes" is. The panel says it
        // quietly — see `reports_metrics`.
        if !self.meta(&driver).map_or(false, |m| m.caps.metrics) {
            self.metrics.clear();
            self.metrics_conn = Some(name);
            self.metrics_error = None;
            return;
        }
        self.metrics_inflight = true;
        self.ask(
            Pending::Metrics { conn: name },
            "instance.metrics",
            json!({ "conn_id": conn_id }),
        );
    }

    /// Repeat it, but ONLY while the panel is open and only at a rate somebody
    /// chose. Leaving the panel stops it, because this is the only place it is
    /// called from and it checks.
    fn poll_metrics(&mut self) {
        if self.rail != Rail::Instance || self.metrics_inflight || self.conns.is_empty() {
            return;
        }
        // The panel being open is the request. A session restored WITH it open
        // is somebody who left it open, so it reads once — and then only again
        // at a rate they chose.
        if self.metrics_at.is_none() && self.metrics_error.is_none() {
            self.ask_metrics();
            return;
        }
        let Some(every) = self.metrics_every else { return };
        let due = self.metrics_at.map_or(true, |t| t.elapsed() >= every);
        if due {
            self.ask_metrics();
        }
    }

    // ── the builder ─────────────────────────────────────────────────────────

    /// Put the builder's choices into the statement box, through the DRIVER's
    /// template. The builder never writes SQL itself; it supplies a projection
    /// and a list of clauses, and the template decides where they go.
    fn sync_builder(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|x| x.id == tab_id) else { return };
        let driver = self.tabs[idx].driver.clone();
        let Some(meta) = self.meta(&driver).cloned() else { return };
        let Some((name, schema)) = self.tabs[idx].object.clone() else { return };

        // Read the typed values back before rendering, or the statement lags a
        // keystroke behind what is on the screen.
        for i in 0..self.tabs[idx].builder.conds.len() {
            if let Some(input) = self.inputs.get(&(tab_id, format!("b:{i}"))) {
                let v = input.read(cx).text().to_string();
                if let Some(c) = self.tabs[idx].builder.conds.get_mut(i) {
                    c.value = v;
                }
            }
        }

        let kind = self.tabs[idx].kind.clone();
        let (columns, clauses) = self.tabs[idx].builder.render(&meta.builder_ops);
        let sql = lode_proto::render_full(
            meta.browse_for(&kind),
            &name,
            schema.as_deref(),
            PAGE,
            &[],
            &clauses,
            &columns,
        );
        self.tabs[idx].sql = sql.clone();
        self.tabs[idx].rendered = sql.clone();
        if let Some(input) = self.inputs.get(&(tab_id, String::new())) {
            input.update(cx, |i, cx| i.set_text(sql, cx));
        }
    }

    fn add_condition(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|x| x.id == tab_id) else { return };
        let first = self
            .tabs[idx]
            .meta_columns
            .first()
            .map(|c| c.name.clone())
            .unwrap_or_default();
        let i = self.tabs[idx].builder.conds.len();
        self.tabs[idx].builder.conds.push(Cond { col: first, op: 0, value: String::new() });
        let colors = input_colors(&self.theme);
        let input = cx.new(|cx| TextInput::new(cx, self.lang.tr("ph.value"), colors));
        self.inputs.insert((tab_id, format!("b:{i}")), input);
        self.sync_builder(tab_id, cx);
    }

    /// Step a condition to the next column. A list of the object's columns is
    /// all there is to choose from — a free-text column name would be a place to
    /// mistype one and find out at run time.
    fn cycle_cond_column(&mut self, tab_id: u64, i: usize) {
        let Some(idx) = self.tabs.iter().position(|x| x.id == tab_id) else { return };
        let names: Vec<String> = self.tabs[idx].meta_columns.iter().map(|c| c.name.clone()).collect();
        if names.is_empty() {
            return;
        }
        if let Some(c) = self.tabs[idx].builder.conds.get_mut(i) {
            let at = names.iter().position(|n| *n == c.col).map_or(0, |p| (p + 1) % names.len());
            c.col = names[at].clone();
        }
    }

    /// none \u{2192} first column ascending \u{2192} descending \u{2192} next column \u{2026}
    fn cycle_order(&mut self, tab_id: u64) {
        let Some(idx) = self.tabs.iter().position(|x| x.id == tab_id) else { return };
        let names: Vec<String> = self.tabs[idx].meta_columns.iter().map(|c| c.name.clone()).collect();
        if names.is_empty() {
            return;
        }
        let b = &mut self.tabs[idx].builder;
        b.order = match b.order.take() {
            None => Some((names[0].clone(), true)),
            Some((c, true)) => Some((c, false)),
            Some((c, false)) => {
                let at = names.iter().position(|n| *n == c).map_or(0, |p| p + 1);
                if at >= names.len() {
                    None
                } else {
                    Some((names[at].clone(), true))
                }
            }
        };
    }

    // ── writing a row ───────────────────────────────────────────────────────

    /// Ask the ENGINE what a change would do. Nothing is written by this.
    fn propose_write(
        &mut self,
        tab_id: u64,
        row: usize,
        set: Vec<(String, Value)>,
        delete: bool,
        _cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        let tab = &self.tabs[idx];
        if !self.meta(&tab.driver).map_or(false, |m| m.caps.edit) {
            self.toast(
                format!("the {} driver does not edit rows", tab.driver),
                true,
            );
            return;
        }
        let key = match row_key(tab, row) {
            Ok(k) => k,
            Err(why) => {
                // The refusal IS the message. Not a disabled button with no
                // explanation, which teaches nothing.
                self.toast(why, true);
                return;
            }
        };
        let Some(conn_id) = self.live(&tab.conn_name).map(|l| l.conn_id) else {
            self.toast(format!("{} is not connected", tab.conn_name), true);
            return;
        };
        let Some((name, schema)) = tab.object.clone() else { return };
        let params = json!({
            "conn_id": conn_id,
            "obj": { "name": name, "schema": schema },
            "key": key,
            "set": set,
            "delete": delete,
        });
        self.ask(
            Pending::RowPlan { tab: tab_id, row, key, set, delete, insert: false },
            "row.write",
            params,
        );
    }

    /// Ask the ENGINE about a NEW row. Nothing is written by this either.
    ///
    /// A box left EMPTY IS LEFT OUT of the row rather than sent as an empty
    /// string, and that is the whole difference between a form and an INSERT
    /// somebody has to write by hand: a column nobody filled in takes its
    /// DEFAULT, which is how an auto-generated key stays the server's to
    /// generate. `null` typed into a box is the other thing — an explicit
    /// NULL, the same word the cell editor has always taken.
    fn propose_insert(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        let tab = &self.tabs[idx];
        if !self.meta(&tab.driver).map_or(false, |m| m.caps.edit) {
            self.toast(format!("the {} driver does not edit rows", tab.driver), true);
            return;
        }
        let Some((name, schema)) = tab.object.clone() else {
            self.toast(self.tr("toast.not_an_object").to_string(), true);
            return;
        };
        let Some(conn_id) = self.live(&tab.conn_name).map(|l| l.conn_id) else {
            self.toast(format!("{} is not connected", tab.conn_name), true);
            return;
        };
        let cols: Vec<String> = tab.meta_columns.iter().map(|c| c.name.clone()).collect();
        let mut set: Vec<(String, Value)> = Vec::new();
        for c in cols {
            let Some(input) = self.inputs.get(&(tab_id, format!("new-{c}"))) else { continue };
            let typed = input.read(cx).text().to_string();
            if typed.is_empty() {
                continue;
            }
            // No `was` to take a type from — there is no row yet — so what was
            // typed travels as what it is and the column it lands in decides
            // what it means. That is what the server does with a literal.
            set.push((c, parse_cell(&typed, None)));
        }
        if set.is_empty() {
            self.toast(self.tr("toast.row_is_empty").to_string(), true);
            return;
        }
        self.ask(
            Pending::RowPlan {
                tab: tab_id,
                row: 0,
                key: Vec::new(),
                set: set.clone(),
                delete: false,
                insert: true,
            },
            "row.write",
            json!({
                "conn_id": conn_id,
                "obj": { "name": name, "schema": schema },
                "key": [],
                "set": set,
                "insert": true,
            }),
        );
    }

    /// Open the form for a new row: one box per column of the OBJECT.
    ///
    /// Per column of the object and not of the RESULT: a browse that selected
    /// three columns is still an insert into a table of ten, and the seven it
    /// did not ask for are exactly the ones somebody needs a box for.
    fn begin_insert(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        if !self.meta(&self.tabs[idx].driver).map_or(false, |m| m.caps.edit) {
            let d = self.tabs[idx].driver.clone();
            self.toast(format!("the {d} driver does not edit rows"), true);
            return;
        }
        if self.tabs[idx].object.is_none() {
            self.toast(self.tr("toast.not_an_object").to_string(), true);
            return;
        }
        if self.tabs[idx].meta_columns.is_empty() {
            self.toast(self.tr("toast.no_columns_yet").to_string(), true);
            return;
        }
        let colors = input_colors(&self.theme);
        let cols: Vec<(String, String)> = self.tabs[idx]
            .meta_columns
            .iter()
            .map(|c| (c.name.clone(), c.type_name.clone()))
            .collect();
        for (name, type_name) in cols {
            // The TYPE as the placeholder: an empty box says what the column
            // will take, and the box is empty for the reason that matters —
            // empty means "leave this one to the table".
            let input = cx.new(|cx| TextInput::new(cx, type_name, colors));
            self.inputs.insert((tab_id, format!("new-{name}")), input);
        }
        // ONE EDITOR AT A TIME, the same rule as the cell card and the
        // document card: two boxes offering to write the same object is a
        // question about which Save belongs to which.
        self.cell_editor = None;
        self.doc_editor = None;
        self.doc_whole = false;
        if let Some(tb) = self.tabs.get_mut(idx) {
            tb.editing = None;
            tb.editing_doc = None;
            tb.inserting = true;
        }
        cx.notify();
    }

    /// Close the new-row form, and throw away what was typed in it.
    fn leave_insert(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let cols: Vec<String> = self
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .map(|t| t.meta_columns.iter().map(|c| c.name.clone()).collect())
            .unwrap_or_default();
        for c in cols {
            self.inputs.remove(&(tab_id, format!("new-{c}")));
        }
        if let Some(tb) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            tb.inserting = false;
        }
        cx.notify();
    }

    /// Repeat the write the engine described, with `confirm`.
    fn apply_write(&mut self, tab_id: u64, _cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        let Some(p) = self.tabs[idx].pending_write.clone() else { return };
        let tab = &self.tabs[idx];
        let Some(conn_id) = self.live(&tab.conn_name).map(|l| l.conn_id) else { return };
        let Some((name, schema)) = tab.object.clone() else { return };
        self.ask(
            Pending::RowApply { tab: tab_id },
            "row.write",
            json!({
                "conn_id": conn_id,
                "obj": { "name": name, "schema": schema },
                "key": p.key,
                "set": p.set,
                "delete": p.delete,
                "insert": p.insert,
                "confirm": true,
            }),
        );
    }

    /// Start editing one cell, loading the input with what is there now.
    /// Put the cursor on a row.
    ///
    /// A click used to go straight to `begin_edit`, so clicking a cell either
    /// opened an editor or raised a toast explaining why it could not — and
    /// there was no way to simply SAY WHICH ROW, which is what a click on a
    /// grid means everywhere else. Selecting is the first click's job; editing
    /// is the second click on a cell of a row already chosen.
    fn select_row(&mut self, tab_id: u64, row: usize, cx: &mut Context<Self>) {
        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            if row >= t.rows.len() {
                return;
            }
            t.selected = Some(row);
            // A detail panel that is open is showing "the row", not "that row".
            if t.detail.is_some() {
                t.detail = Some(row);
            }
        }
        cx.notify();
    }

    /// A click on a cell: choose the row, and edit only if the row was already
    /// chosen. The reason a cell cannot be edited goes in the STATUS line, not
    /// in a toast — a toast for something somebody merely clicked past is noise,
    /// and this one fired on every click on a key column.
    fn click_cell(&mut self, tab_id: u64, row: usize, col: usize, cx: &mut Context<Self>) {
        let already = self
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .map_or(false, |t| t.selected == Some(row));
        // The CELL cursor goes where the click did, whichever of the two
        // things the click turns out to mean: `ctrl-c` after a click must copy
        // the cell that was clicked.
        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            if let Some(at) = t.grid_columns().iter().position(|(i, _)| *i == col) {
                t.cursor_col = at;
            }
        }
        if !already {
            self.select_row(tab_id, row, cx);
            return;
        }
        self.begin_edit(tab_id, row, col, cx);
    }

    fn begin_edit(&mut self, tab_id: u64, row: usize, col: usize, cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        if !column_editable(&self.tabs[idx], col) {
            let why = match self.tabs[idx].columns.get(col) {
                Some(c) if self.tabs[idx].meta_columns.iter().any(|m| m.name == c.name) => {
                    format!("{} is part of the key — changing it would move the row", c.name)
                }
                Some(c) => format!("{} is not a column of the table, so there is nothing to write it to", c.name),
                None => "no such column".into(),
            };
            self.status = why;
            cx.notify();
            return;
        }
        if let Err(why) = row_key(&self.tabs[idx], row) {
            self.toast(why, true);
            return;
        }
        let now = self.tabs[idx]
            .rows
            .get(row)
            .and_then(|r| r.get(col))
            .map(|v| cell_text(v).unwrap_or_default())
            .unwrap_or_default();
        // EDITED IN A CARD, not in the cell.
        //
        // The cell is as wide as its column and one line tall, so a one-line
        // box in it showed a sentence twenty characters at a time with no way
        // to scroll and no way to see what was being changed. A note or a URL
        // — the values most worth correcting — were the ones it could not
        // show at all.
        //
        // The card uses the SAME editor the statement box does, so the value
        // wraps onto as many lines as it needs, scrolls past sixteen, and
        // brings undo, selection and the keys with it rather than a second
        // implementation of all three.
        let colors = input_colors(&self.theme);
        let (theme, scale, font) = (self.theme.clone(), self.scale, self.font_family.clone());
        let ed = cx.new(|cx| {
            crate::editor_el::Editor::new(
                &now,
                crate::editor_el::Flavour::Plain,
                colors,
                theme,
                scale,
                font,
                cx,
            )
        });
        // Ctrl-Enter commits and escape leaves — the editor's own Run and
        // Escaped, which is what those keys already mean in the statement box.
        // A plain Enter inserts a newline, because this box holds a value that
        // may have one.
        cx.subscribe(&ed, move |this, _, ev: &crate::editor_el::EditorEvent, cx| {
            match ev {
                crate::editor_el::EditorEvent::Run
                | crate::editor_el::EditorEvent::RunNewTab => {
                    this.commit_edit(tab_id, cx);
                    cx.notify();
                }
                crate::editor_el::EditorEvent::Escaped => {
                    if let Some(tb) = this.tabs.iter_mut().find(|x| x.id == tab_id) {
                        tb.editing = None;
                    }
                    this.cell_editor = None;
                    cx.notify();
                }
                _ => {}
            }
        })
        .detach();
        // ONE EDITOR AT A TIME. A cell card and a whole-row card open
        // together are two boxes offering to write the same row, and which
        // of them the Save button belongs to is a question nobody should
        // have to answer.
        self.doc_editor = None;
        self.doc_whole = false;
        if let Some(tb) = self.tabs.get_mut(idx) {
            tb.editing_doc = None;
        }
        self.cell_editor = Some((tab_id, ed));
        self.cell_focus = true;
        self.tabs[idx].editing = Some((row, col));
        // Focus is taken on the next frame, once the field exists in the tree.
        cx.defer(move |cx| {
            cx.refresh_windows();
        });
    }

    /// Take what was typed and ask about it. A value is sent as TEXT unless it
    /// parses as a number or is literally `null` — the engine binds whatever it
    /// gets, so what matters here is not inventing a type the person did not.
    fn commit_edit(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        let Some((row, col)) = self.tabs[idx].editing else { return };
        let Some((_, ed)) = self.cell_editor.as_ref().filter(|(id, _)| *id == tab_id) else {
            return;
        };
        let typed = ed.read(cx).text();
        let Some(name) = self.tabs[idx].columns.get(col).map(|c| c.name.clone()) else { return };
        let was = self.tabs[idx].rows.get(row).and_then(|r| r.get(col)).cloned();
        let value = parse_cell(&typed, was.as_ref());
        if Some(&value) == was.as_ref() {
            self.tabs[idx].editing = None;
            self.cell_editor = None;
            return;
        }
        self.cell_editor = None;
        self.propose_write(tab_id, row, vec![(name, value)], false, cx);
    }

    /// Open one document for editing, as a whole.
    ///
    /// Every writable top-level field gets a box, filled in. The alternative —
    /// a JSON text editor — would mean building a multi-line text widget inside
    /// the same component that masks passwords, and a parse error would become
    /// a new way to lose an edit. A document is a set of fields; this edits the
    /// set, and sends it as one write.
    fn begin_doc_edit(&mut self, tab_id: u64, row: usize, whole: bool, cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        if !self.meta(&self.tabs[idx].driver).map_or(false, |m| m.caps.edit) {
            let d = self.tabs[idx].driver.clone();
            self.toast(format!("the {d} driver does not edit rows"), true);
            return;
        }
        if let Err(why) = row_key(&self.tabs[idx], row) {
            self.toast(why, true);
            return;
        }
        let colors = input_colors(&self.theme);
        let cols: Vec<(usize, String)> = self.tabs[idx]
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| (i, c.name.clone()))
            .collect();
        for (ci, name) in cols {
            if !column_editable(&self.tabs[idx], ci) {
                continue;
            }
            let now = self.tabs[idx]
                .rows
                .get(row)
                .and_then(|r| r.get(ci))
                .map(|v| cell_text(v).unwrap_or_default())
                .unwrap_or_default();
            let input = cx.new(|cx| {
                let mut i = TextInput::new(cx, "", colors);
                i.set_text(now, cx);
                i
            });
            self.inputs.insert((tab_id, format!("doc-{name}")), input);
        }
        // AND the whole of it, as JSON, for the other way of editing the
        // same document. Built here rather than when the switch is thrown,
        // so throwing the switch cannot lose what was typed on the other
        // side of it — the two are filled from the same row at the same
        // moment and diverge only as somebody edits one.
        let doc = self.tabs[idx].document(row);
        let pad = " ".repeat(self.json_indent as usize);
        let text = {
            let mut buf = Vec::new();
            let fmt = serde_json::ser::PrettyFormatter::with_indent(pad.as_bytes());
            let mut ser = serde_json::Serializer::with_formatter(&mut buf, fmt);
            match serde::Serialize::serialize(&doc, &mut ser) {
                Ok(()) => String::from_utf8(buf).unwrap_or_else(|_| "{}".into()),
                Err(_) => "{}".into(),
            }
        };
        let colors = input_colors(&self.theme);
        let (theme, scale, font) = (self.theme.clone(), self.scale, self.font_family.clone());
        let ed = cx.new(|cx| {
            crate::editor_el::Editor::new(
                &text,
                crate::editor_el::Flavour::Json,
                colors,
                theme,
                scale,
                font,
                cx,
            )
        });
        cx.subscribe(&ed, move |this, _, ev: &crate::editor_el::EditorEvent, cx| {
            match ev {
                crate::editor_el::EditorEvent::Run
                | crate::editor_el::EditorEvent::RunNewTab => {
                    this.commit_doc_json(tab_id, cx);
                    cx.notify();
                }
                crate::editor_el::EditorEvent::Escaped => {
                    this.leave_doc_edit(tab_id, cx);
                    cx.notify();
                }
                _ => {}
            }
        })
        .detach();
        // And the other way round — see `begin_edit`.
        self.cell_editor = None;
        if let Some(tb) = self.tabs.get_mut(idx) {
            tb.editing = None;
        }
        self.doc_editor = Some((tab_id, ed));
        self.doc_whole = whole;
        self.doc_focus = whole;
        self.tabs[idx].editing_doc = Some(row);
        cx.notify();
    }

    /// Close the open document editor, whichever way it was being edited.
    fn leave_doc_edit(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(tb) = self.tabs.iter_mut().find(|x| x.id == tab_id) {
            tb.editing_doc = None;
        }
        self.doc_editor = None;
        cx.notify();
    }

    /// Save a document EDITED AS JSON: parse it, and send what changed.
    ///
    /// The same write as the field-by-field way — the same diff, the same
    /// `row.write`, the same confirmation — because they are two ways of
    /// saying one thing and a second write path would be a second set of
    /// rules about what a save does.
    ///
    /// JSON THAT DOES NOT PARSE IS NOT SENT. The message says so and the text
    /// stays exactly as it was typed: throwing away somebody's edit because
    /// of a missing brace is the worst thing this could do.
    fn commit_doc_json(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        let Some(row) = self.tabs[idx].editing_doc else { return };
        let Some((_, ed)) = self.doc_editor.as_ref().filter(|(id, _)| *id == tab_id) else {
            return;
        };
        let typed = ed.read(cx).text();
        let parsed: Value = match serde_json::from_str(&typed) {
            Ok(v) => v,
            Err(why) => {
                self.toast(format!("{}: {why}", self.tr("json.bad")), true);
                cx.notify();
                return;
            }
        };
        let Value::Object(fields) = parsed else {
            self.toast(self.tr("json.not_object").to_string(), true);
            cx.notify();
            return;
        };
        // Only the columns this client knows how to address, and only the
        // ones that CHANGED. A field invented in the text is not written: it
        // is not a column of the row, so there is nothing to write it to.
        let cols: Vec<(usize, String)> = self.tabs[idx]
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| (i, c.name.clone()))
            .collect();
        let mut set: Vec<(String, Value)> = Vec::new();
        for (ci, name) in cols {
            if !crate::workspace::column_editable(&self.tabs[idx], ci) {
                continue;
            }
            let Some(now) = fields.get(&name) else { continue };
            let was = self.tabs[idx].rows.get(row).and_then(|r| r.get(ci));
            if Some(now) != was {
                set.push((name, now.clone()));
            }
        }
        if set.is_empty() {
            self.leave_doc_edit(tab_id, cx);
            self.toast(self.tr("result.unchanged").to_string(), false);
            return;
        }
        self.propose_write(tab_id, row, set, false, cx);
    }

    /// Send every field that CHANGED, as one write.
    ///
    /// Unchanged fields are left out rather than rewritten with what they
    /// already hold: a write that touches a column somebody did not edit is a
    /// write they did not ask for, and it would show up in the audit log as one.
    fn commit_doc_edit(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        let Some(row) = self.tabs[idx].editing_doc else { return };
        let cols: Vec<(usize, String)> = self.tabs[idx]
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| (i, c.name.clone()))
            .collect();
        let mut set: Vec<(String, Value)> = Vec::new();
        for (ci, name) in cols {
            let Some(input) = self.inputs.get(&(tab_id, format!("doc-{name}"))) else { continue };
            let typed = input.read(cx).text().to_string();
            let was = self.tabs[idx].rows.get(row).and_then(|r| r.get(ci)).cloned();
            let value = parse_cell(&typed, was.as_ref());
            if Some(&value) != was.as_ref() {
                set.push((name, value));
            }
        }
        if set.is_empty() {
            self.tabs[idx].editing_doc = None;
            self.toast(self.tr("result.unchanged").to_string(), false);
            cx.notify();
            return;
        }
        self.propose_write(tab_id, row, set, false, cx);
    }

    /// Put one run in the engine's history, once.
    ///
    /// The history is the ENGINE's, so what this client runs shows up in the
    /// editor's log too. Filed when it is OVER, with the state it reached:
    /// writing it at launch would mean every row said "running".
    fn record_run(&mut self, tab_id: u64, state: &str, ms: u64, rows: Option<u64>) {
        let found = self.tabs.iter_mut().find(|t| t.id == tab_id).and_then(|t| {
            if t.recorded || t.sql.trim().is_empty() {
                return None;
            }
            t.recorded = true;
            let what = if t.ran.trim().is_empty() { t.sql.clone() } else { t.ran.clone() };
            Some((what.trim().to_string(), t.conn_name.clone(), t.driver.clone()))
        });
        let Some((sql, conn, driver)) = found else { return };
        self.ask(
            Pending::Ignore("history"),
            "store.history.record",
            json!({
                "conn": conn, "driver": driver, "statement": sql,
                "state": state, "ms": ms, "rows": rows
            }),
        );
    }

    /// Let go of a call the client no longer has a tab for.
    ///
    /// A call that is still WORKING is cancelled and nothing more. Releasing it
    /// in the same breath would be wrong in a way that is easy to miss: release
    /// drops the engine's handle, and dropping a handle is not the same as
    /// telling a query to stop — and the two requests are separate lines, so
    /// the release can be read first and the cancel then finds nothing. The
    /// engine answers a cancel with a `query.state`, and the release happens
    /// there (see the orphan branch) once there is nothing left to stop.
    fn let_go_of_call(&mut self, call_id: u64, running: bool) {
        // NOT while an export is reading it. The export walks the engine's
        // buffer for this very call; releasing it would end the file halfway
        // with "no such call", and the file would look finished.
        if self.exporting.as_ref().map(|e| e.call_id) == Some(call_id) {
            self.calls.remove(&call_id);
            return;
        }
        self.calls.remove(&call_id);
        if running {
            self.ask(Pending::Ignore("cancel"), "query.cancel", json!({ "call_id": call_id }));
        } else {
            self.call_tasks.remove(&call_id);
            self.ask(Pending::Ignore("release"), "query.release", json!({ "call_id": call_id }));
        }
    }

    fn cancel_active(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let Some(call_id) = tab.call_id else { return };
        self.ask(Pending::Ignore("cancel"), "query.cancel", json!({ "call_id": call_id }));
    }

    fn clear_finished(&mut self) {
        self.tasks.retain(|t| t.running());
    }

    // ── painting ─────────────────────────────────────────────────────────────

    /// Switch theme now, and remember it.
    ///
    /// Everything is drawn from `self.theme` each frame, so there is nothing to
    /// repaint by hand: one assignment and the next frame is the new theme. The
    /// input fields are the exception — they cache their colours — so they are
    /// handed the new ones here.
    pub fn use_theme(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(path) = self.themes.get(name).cloned() else { return };
        match theme::load(&path) {
            Ok(t) => {
                self.theme = t;
                self.theme_name = name.to_string();
                let colors = input_colors(&self.theme);
                for input in self.all_inputs() {
                    input.update(cx, |i, cx| i.set_colors(colors, cx));
                }
                // The SEPARATE WINDOWS too. They are handed a theme when they
                // open and were never told about a change, so a connection or
                // tunnel window left open through one kept the old palette
                // entirely — not just its fields.
                let th = self.theme.clone();
                if let Some(h) = self.form_window.clone() {
                    let _ = h.update(cx, |f, _, cx| f.set_theme(th.clone(), cx));
                }
                if let Some(h) = self.profile_window.clone() {
                    let _ = h.update(cx, |f, _, cx| f.set_theme(th.clone(), cx));
                }
                // The SETTINGS window is pushed from `pump`, not from here.
                //
                // The theme is almost always changed from inside that window,
                // so reaching into it here is the re-entrant update gpui
                // refuses — the theme applied to the main window, to the
                // connection window and to every editor, and not to the one
                // place somebody was looking at. The tick stayed on the old
                // theme for the same reason.
                self.poke_settings(cx);
                // And every open statement editor: it draws the statement in
                // the theme's own syntax colours, so a theme change that missed
                // it would leave the one place with the most colour in it
                // wearing the old palette.
                let eds: Vec<_> = self.editors.values().cloned().collect();
                for ed in eds {
                    let (th, co) = (self.theme.clone(), colors);
                    ed.update(cx, |e, cx| e.set_colors(co, th, cx));
                }
                self.remember();
                self.toast(format!("theme: {name}"), false);
                cx.notify();
            }
            // A theme file that will not parse says WHICH file and why, rather
            // than leaving the old one up with no explanation.
            Err(e) => {
                self.toast(format!("{name}: {e}"), true);
                self.log_push("error", format!("{name}: {e}"));
            }
        }
    }

    /// Everything the settings window shows of this window's own state.
    ///
    /// Read FRESH on every paint rather than copied in when the window opens: a
    /// copy is a second truth, and the first time somebody changed the text
    /// size from the keyboard the settings window would be showing the old
    /// number beside a stepper that moves the new one.
    pub fn appearance(&self) -> crate::settings::Appearance {
        crate::settings::Appearance {
            font_asked: self.font_asked.clone(),
            icon_asked: self.icon_asked.clone(),
            secrets_only_from_a_source: self.secrets_from_a_source,
            keys: self.key_over.clone(),
            theme_name: self.theme_name.clone(),
            themes: self.themes.keys().cloned().collect(),
            theme_dirs: theme::theme_dirs().iter().map(|d| d.display().to_string()).collect(),
            base: self.scale.base(),
            icon: self.scale.icon_size(),
            lang: self.lang,
            json_indent: self.json_indent,
            font_family: self.font_family.clone(),
            icon_family: self.icon_family.clone(),
        }
    }

    /// Ask the engine to resolve a sign-in for real.
    ///
    /// "Usable" is read off a config file; this is the engine actually trying
    /// it. A provider that reads as usable and fails when picked is what the
    /// Access page exists to prevent, and only the engine can tell the two
    /// apart.
    pub fn access_test(&mut self, profile: &str) {
        self.ask(
            Pending::AccessTest { profile: profile.to_string() },
            "access.test",
            json!({ "profile": profile }),
        );
        self.status = format!("testing {profile}\u{2026}");
    }

    /// Store a sign-in as a reusable profile.
    ///
    /// The engine stores the profile's NAME, never its key: the credential
    /// stays where the AWS tools rotate it.
    pub fn access_import(&mut self, profile: &str) {
        self.ask(
            Pending::AccessImport { profile: profile.to_string() },
            "access.import",
            json!({ "profile": profile }),
        );
    }

    /// Read an older client's store, and say what came across.
    pub fn import_store(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import".into()),
        });
        cx.spawn(async move |this, cx| {
            // A cancelled dialog is not an error, and neither is a dialog the
            // platform refuses to open: nothing was chosen, so nothing happens.
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(path) = paths.into_iter().next() {
                    let path = path.to_string_lossy().to_string();
                    let _ = this.update(cx, |w: &mut Workspace, _| {
                        w.ask(Pending::StoreImport, "store.import", json!({ "path": path }));
                    });
                }
            }
        })
        .detach();
    }

    /// The schema changes this connection's driver can write out, as
    /// `(op, label)`.
    /// The schema changes this connection's driver can write out for ONE
    /// kind of thing, as `(op, label)`.
    ///
    /// Filtered by what the DRIVER said each op is done to. The client used
    /// to decide this itself — `if index { op == "drop_index" } else { … }`
    /// — which is a guess from one op's name, and a dialect that declared a
    /// second index operation would have had it offered on columns.
    fn ddl_ops_for(&self, conn: &str, scope: lode_proto::DdlScope) -> Vec<(String, String)> {
        self.live(conn)
            .and_then(|l| self.meta(&l.driver))
            .map(|m| {
                m.ddl_ops
                    .iter()
                    .filter(|d| d.scope == scope)
                    .map(|d| (d.op.clone(), d.label.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Write a schema change into the editor.
    ///
    /// GENERATED, never run. It lands in the active tab's statement box where
    /// it can be read, edited and then run through everything a statement goes
    /// through — the policy, the classification, the audit log. A menu item
    /// that altered a table directly would be a schema change nobody reviewed,
    /// and the one thing every client of a database gets wrong once.
    ///
    /// The placeholders a person has to fill in are left as WORDS in angle
    /// brackets rather than prompted for: `<name> <type>` in a statement says
    /// what is missing better than two dialogs, and it is already in the place
    /// where it has to be typed.
    /// OPEN THE FORM for a schema change, filled in as far as it can be.
    ///
    /// Nothing is written and nothing is run: this collects what the driver
    /// said it needs, and `write_ddl` then renders the statement into the
    /// editor where a person reads it before running it. That is the same
    /// arrangement as before — a schema change that happens because somebody
    /// picked a menu item is a schema change nobody reviewed — with the
    /// difference that the holes are filled in by somebody who can see them
    /// rather than left as `<type>` for them to find.
    fn open_ddl(
        &mut self,
        conn: &str,
        table: &str,
        schema: Option<&str>,
        field: &str,
        op: &str,
        index: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(driver) = self.live(conn).map(|l| l.driver.clone()) else { return };
        let Some(meta) = self.meta(&driver).cloned() else { return };
        let Some(spec) = meta.ddl_ops.iter().find(|d| d.op == op).cloned() else {
            self.toast(
                self.tr("ddl.unknown").replace("{driver}", &driver).replace("{op}", op),
                true,
            );
            return;
        };
        let (column, index_name) = if index { (String::new(), field.to_string()) } else { (field.to_string(), String::new()) };
        // The suggestion each hole starts with, with `{table}` and `{column}`
        // put in — an index gets offered a name made out of what it is being
        // created on, which is the name somebody would have typed.
        let values: Vec<String> = spec
            .asks
            .iter()
            .map(|a| {
                a.suggest
                    .replace("{table}", table)
                    .replace("{column}", &column)
                    .replace("{index}", &index_name)
            })
            .collect();
        let mut rows: std::collections::BTreeMap<usize, Vec<Vec<bool>>> = Default::default();
        for (i, a) in spec.asks.iter().enumerate() {
            if let lode_proto::AskKind::Rows { row } = &a.kind {
                // ONE row to start with. A group that starts empty is a form
                // with nothing in it and a `+` nobody has noticed yet.
                rows.insert(i, vec![vec![false; row.asks.len()]]);
                self.ddl_row_inputs(i, 0, row, cx);
                continue;
            }
            let input = cx.new(|cx| {
                let mut x = TextInput::new(cx, "", input_colors(&self.theme));
                x.set_text(values[i].clone(), cx);
                x
            });
            self.inputs.insert((0, format!("ddl-{i}")), input);
        }
        self.ddl = Some(DdlForm {
            conn: conn.to_string(),
            table: table.to_string(),
            schema: schema.map(str::to_string),
            column,
            op: op.to_string(),
            label: spec.label.clone(),
            asks: spec.asks.clone(),
            flags: spec.asks.iter().map(|_| false).collect(),
            rows,
        });
        cx.notify();
    }

    /// The boxes of ONE row of a repeating group.
    ///
    /// Keyed by ask, row and field, so a row added at the bottom cannot take
    /// over the boxes of the row above it — which is what keying by position
    /// alone would do the moment a row in the middle is removed.
    fn ddl_row_inputs(&mut self, ask: usize, row_ix: usize, row: &lode_proto::DdlRow, cx: &mut Context<Self>) {
        for f in &row.asks {
            let suggest = f.suggest.clone();
            let input = cx.new(|cx| {
                let mut x = TextInput::new(cx, "", input_colors(&self.theme));
                x.set_text(suggest, cx);
                x
            });
            self.inputs
                .insert((0, format!("ddl-{ask}-{row_ix}-{}", f.key)), input);
        }
    }

    /// Render the filled-in statement into the editor.
    fn write_ddl(&mut self, cx: &mut Context<Self>) {
        let Some(form) = self.ddl.clone() else { return };
        let (conn, table, op) = (form.conn.clone(), form.table.clone(), form.op.clone());
        let schema = form.schema.clone();
        let Some(driver) = self.live(&conn).map(|l| l.driver.clone()) else { return };
        let Some(meta) = self.meta(&driver).cloned() else { return };
        // One value per hole, under the key the driver named it with. A flag
        // contributes the word a template expects when it is on — `UNIQUE`
        // for SQL, `true` for a JSON command — and nothing when it is off.
        let mut values: Vec<(String, String)> = Vec::new();
        for (i, a) in form.asks.iter().enumerate() {
            let text = match &a.kind {
                // The WORDS ARE THE DRIVER'S: `UNIQUE`, ` NOT NULL`, or
                // `true` for a command document. This client used to work
                // them out from the key, which was right for `unique` and
                // wrong for everything else there was ever going to be.
                lode_proto::AskKind::Flag { on, off } => {
                    let set = form.flags.get(i).copied().unwrap_or(false);
                    if set { on.clone() } else { off.clone() }
                }
                // A repeating group is rendered with the row template the
                // driver declared, and joined the way it said to join it.
                lode_proto::AskKind::Rows { row } => {
                    let rows = form.rows.get(&i).cloned().unwrap_or_default();
                    let filled: Vec<Vec<(String, String)>> = rows
                        .iter()
                        .enumerate()
                        .map(|(r, flags)| {
                            row.asks
                                .iter()
                                .enumerate()
                                .map(|(fi, f)| {
                                    let v = match &f.kind {
                                        lode_proto::AskKind::Flag { on, off } => {
                                            if flags.get(fi).copied().unwrap_or(false) {
                                                on.clone()
                                            } else {
                                                off.clone()
                                            }
                                        }
                                        _ => self
                                            .inputs
                                            .get(&(0, format!("ddl-{i}-{r}-{}", f.key)))
                                            .map(|x| x.read(cx).text().to_string())
                                            .unwrap_or_default(),
                                    };
                                    (f.key.clone(), v)
                                })
                                .collect()
                        })
                        .collect();
                    lode_proto::render_ddl_rows(row, &filled)
                }
                _ => self
                    .inputs
                    .get(&(0, format!("ddl-{i}")))
                    .map(|x| x.read(cx).text().to_string())
                    .unwrap_or_default(),
            };
            values.push((a.key.clone(), text));
        }
        // AN OBJECT THAT DOES NOT EXIST YET is named by the ask called
        // `name`, and that name is what `{qualified}` is built from — the
        // engine says so with `creates`, because the alternative is a client
        // writing `CREATE TABLE .users`.
        let creates = meta
            .ddl_ops
            .iter()
            .find(|d| d.op == op)
            .is_some_and(|d| d.scope == lode_proto::DdlScope::New);
        let table = if creates {
            values
                .iter()
                .find(|(k, _)| k == "name")
                .map(|(_, v)| v.trim().to_string())
                .unwrap_or_default()
        } else {
            table
        };
        if creates && table.is_empty() {
            self.toast(self.tr("ddl.needs_name"), true);
            return;
        }
        let Some(stmt) = lode_proto::render_ddl(&meta, &op, &table, schema.as_deref(), &values)
        else {
            self.toast(
                self.tr("ddl.unknown").replace("{driver}", &driver).replace("{op}", &op),
                true,
            );
            return;
        };
        self.ddl = None;
        let conn = conn.as_str();
        // A STRUCTURED DRIVER HAS NO EDITOR TO WRITE INTO.
        //
        // Mongo's tab is a form — Filter, Project, Sort, Limit — and the
        // statement box is drawn only for the drivers whose language is
        // typed. So a command document written "into the editor" went into a
        // box nobody draws, and creating a collection did nothing anybody
        // could see. It goes in front of the person instead, as the card
        // that already exists for a statement waiting to be read: the same
        // promise either way, which is that nothing runs unread.
        let structured = meta.is_structured();
        // INTO THE ACTIVE TAB, or a new one when there is nothing to put it
        // in: a statement written into a tab that is showing a result replaces
        // what was being read, which is somebody's place in a page of rows.
        let target = self
            .tabs
            .get(self.active)
            .filter(|t| t.conn_name == conn && t.board.is_none() && t.script.is_none())
            .map(|t| t.id);
        match target {
            Some(id) => {
                if structured {
                    let read_it = self.tr("ddl.read_it");
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
                        t.confirm = Some((stmt.clone(), read_it.to_string()));
                    }
                } else {
                    if let Some(ed) = self.editors.get(&id).cloned() {
                        ed.update(cx, |e, cx| e.set_text(&stmt, cx));
                    }
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
                        t.sql = stmt.clone();
                    }
                }
            }
            None => {
                let title = crate::workspace::draft_title(&stmt);
                let Some(live) = self.live(conn) else { return };
                let driver = live.driver.clone();
                let meta = self.meta(&driver).cloned();
                let id = self.next_tab;
                self.next_tab += 1;
                let mut tab =
                    Tab::new(id, conn.to_string(), driver, title, meta.as_ref());
                tab.sql = stmt.clone();
                if structured {
                    tab.confirm = Some((stmt.clone(), self.tr("ddl.read_it").to_string()));
                }
                self.tabs.push(tab);
                self.active = self.tabs.len() - 1;
                let hint = meta.as_ref().map(|m| m.hint.clone()).unwrap_or_default();
                self.make_editor(id, Some(&hint), &stmt, cx);
                crate::workspace::mru_touch(&mut self.mru, id);
            }
        }
        self.status = self.tr("ddl.written").to_string();
        self.remember();
        cx.notify();
    }

    /// Change what a key does, or put its default back.
    ///
    /// REBOUND at once, not on the next start: a setting that needs a restart
    /// is a setting nobody believes they have changed. gpui's bindings are
    /// replaced wholesale, which is why everything is bound again rather than
    /// one line being patched.
    pub fn set_key_override(&mut self, action: &str, keystroke: &str, cx: &mut Context<Self>) {
        let want = keystroke.trim().to_string();
        if want.is_empty() {
            self.key_over.remove(action);
        } else if !crate::app::valid_keystroke(&want) {
            self.toast(format!("{want:?} is not a keystroke"), true);
            return;
        } else {
            // WHO ELSE has it. Two actions on one key is a key that does
            // whichever gpui resolves first, which is not something to find out
            // by pressing it.
            let clash = KEYMAP
                .iter()
                .find(|(_, _, name, default)| {
                    *name != action
                        && self.key_over.get(*name).map(String::as_str).unwrap_or(default) == want
                })
                .map(|(_, label, _, _)| *label);
            if let Some(other) = clash {
                self.toast(format!("{want} is already {other}"), true);
                return;
            }
            self.key_over.insert(action.to_string(), want);
        }
        self.remember();
        // The session is written on a debounce and the binding is read from the
        // session at startup; this one is written NOW, because a key changed
        // and then lost in a crash is a key somebody changed twice.
        self.write_session();
        let over = self.key_over.clone();
        bind_changeable(cx, &over);
        self.poke_settings(cx);
        cx.notify();
    }

    /// Ask the wallet what it is, and do a thing to it.
    ///
    /// The passphrase goes out on the engine's stdin, as every other secret
    /// does, and this window keeps no copy: the string handed in here is the
    /// last of it.
    pub fn wallet_do(&mut self, what: &'static str, pass: String) {
        match what {
            "unlock" => self.ask(
                Pending::WalletDid { what: "unlocked" },
                "vault.unlock",
                json!({ "password": pass }),
            ),
            "create" => self.ask(
                Pending::WalletDid { what: "made" },
                "vault.create",
                json!({ "password": pass }),
            ),
            "lock" => {
                self.ask(Pending::WalletDid { what: "locked" }, "vault.lock", json!({}))
            }
            _ => {}
        }
    }

    /// Open the wallet for the CONNECTION window, and tell it what happened.
    ///
    /// The same `vault.unlock` the settings page sends. It is here because
    /// the answer has to come back to the window that asked — a window that
    /// is mid-save on a field whose secret is waiting.
    pub fn unlock_for_form(
        &mut self,
        pass: String,
        field: Option<String>,
        form: WeakEntity<ConnectionForm>,
    ) {
        self.ask(
            Pending::WalletForForm { field, form },
            "vault.unlock",
            json!({ "password": pass }),
        );
    }

    /// What the wallet is, asked when the settings window opens and after
    /// anything that could have changed it.
    pub fn ask_wallet(&mut self) {
        if self.hello.as_ref().is_some_and(|h| h.proto >= 24) {
            self.ask(Pending::WalletStatus, "vault.status", json!({}));
        }
    }

    /// Whether a password may be saved as typed.
    pub fn toggle_literal_secrets(&mut self, cx: &mut Context<Self>) {
        self.secrets_from_a_source = !self.secrets_from_a_source;
        self.remember();
        self.poke_settings(cx);
        cx.notify();
    }

    /// Look for theme files again, and say what changed. Folders are read at
    /// startup, and a theme dropped in afterwards is the ordinary case.
    pub fn rescan_themes(&mut self, cx: &mut Context<Self>) {
        let before = self.themes.len();
        self.themes = theme::discover();
        let now = self.themes.len();
        self.toast(format!("{now} theme(s) found, was {before}"), false);
        self.poke_settings(cx);
        cx.notify();
    }

    /// Draw in a different font, from now on.
    ///
    /// Both windows and the editors are told: a font chosen in Settings that
    /// only took effect in Settings would be a font nobody chose.
    ///
    /// The ICON font follows the text font when it was never picked by hand,
    /// because that is how it was chosen in the first place — see
    /// `pick_icon_font`. A font picked for the icons on purpose is left alone.
    pub fn set_text_font(&mut self, name: String, cx: &mut Context<Self>) {
        if name.is_empty() || name == self.font_family {
            return;
        }
        self.font_family = name.clone();
        if !self.icon_font_chosen {
            self.icon_family = pick_icon_font(cx, &name);
            self.missing_glyphs = missing_in(cx, &self.icon_family);
        }
        self.remember();
        self.poke_settings(cx);
        self.poke_editors(cx);
        cx.notify();
    }

    /// Draw the ICONS in a different font.
    ///
    /// Allowed even when it does not have the glyphs: the page says which are
    /// missing, and refusing a choice somebody made deliberately — a font that
    /// covers the four marks they actually look at — would be this window
    /// deciding for them. What it must not do is hide the fact.
    pub fn set_icon_font(&mut self, name: String, cx: &mut Context<Self>) {
        if name.is_empty() {
            return;
        }
        self.icon_family = name;
        self.icon_font_chosen = true;
        self.missing_glyphs = missing_in(cx, &self.icon_family);
        self.remember();
        self.poke_settings(cx);
        cx.notify();
    }

    pub fn set_base(&mut self, base: f32, cx: &mut Context<Self>) {
        self.scale = self.scale.with_base(base);
        self.remember();
        self.poke_editors(cx);
        self.poke_settings(cx);
        cx.notify();
    }

    pub fn set_icon(&mut self, size: f32, cx: &mut Context<Self>) {
        self.scale = self.scale.with_icon(size);
        self.remember();
        self.poke_editors(cx);
        self.poke_settings(cx);
        cx.notify();
    }

    pub fn reset_scale(&mut self, cx: &mut Context<Self>) {
        self.scale = Metrics::new(crate::metrics::DEFAULT_BASE);
        self.remember();
        self.poke_editors(cx);
        self.poke_settings(cx);
        cx.notify();
    }

    pub fn set_lang(&mut self, lang: Lang, cx: &mut Context<Self>) {
        self.lang = lang;
        self.relabel_inputs(cx);
        // The SEPARATE WINDOWS too. A connection window left open through a
        // language change kept its English labels, which reads as a half-done
        // translation rather than as a window nobody told.
        if let Some(h) = self.form_window.clone() {
            let _ = h.update(cx, |f, _, cx| f.set_lang(lang, cx));
        }
        self.remember();
        // The settings window reads the language off this one as it paints, so
        // it needs only the nudge.
        self.poke_settings(cx);
        cx.notify();
    }

    pub fn set_json_indent(&mut self, n: u8, cx: &mut Context<Self>) {
        self.json_indent = n;
        self.remember();
        self.poke_settings(cx);
        cx.notify();
    }

    /// The saved profiles of one kind, and who points at each — what the
    /// settings window lists.
    pub fn profile_rows(&self, kind: &str) -> Vec<ProfileRow> {
        self.profiles.get(kind).cloned().unwrap_or_default()
    }

    /// What a separate window inherits from this one: the palette, the scale,
    /// the two fonts and the language. See `widgets::Look`.
    pub fn look(&self) -> crate::widgets::Look {
        crate::widgets::Look {
            theme: self.theme.clone(),
            scale: self.scale,
            text_font: self.font_family.clone(),
            icon_font: self.icon_family.clone(),
            lang: self.lang,
        }
    }

    /// What the engine has said, for the settings window's reporting pages.
    pub fn facts(&self) -> crate::settings::Facts {
        let pair = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        crate::settings::Facts {
            proto: self.hello.as_ref().map(|h| h.proto).unwrap_or(0),
            version: self
                .hello
                .as_ref()
                .and_then(|h| h.version.clone())
                .unwrap_or_default(),
            engine_binary: self
                .engine
                .as_ref()
                .map(|e| e.binary().display().to_string())
                .unwrap_or_default(),
            store_path: self.store_path.clone(),
            store_ok: self.store_ok,
            audit_mode: self.audit_mode.clone(),
            external: self
                .hello
                .as_ref()
                .map(|h| h.external.clone())
                .unwrap_or_default()
                .iter()
                .map(|e| {
                    (
                        pair(e, "name"),
                        pair(e, "kind"),
                        e.get("ok").and_then(Value::as_bool).unwrap_or(false),
                        pair(e, "error"),
                    )
                })
                .collect(),
            access: self
                .access
                .iter()
                .map(|a| {
                    (
                        pair(a, "name"),
                        pair(a, "kind"),
                        a.get("usable").and_then(Value::as_bool).unwrap_or(false),
                        pair(a, "why"),
                    )
                })
                .collect(),
            approvals: self
                .approvals
                .iter()
                .map(|a| {
                    (
                        a.get("id")
                            .map(|x| x.to_string().trim_matches('"').to_string())
                            .unwrap_or_default(),
                        pair(a, "statement"),
                        pair(a, "state"),
                    )
                })
                .collect(),
        }
    }

    /// Hand the open editors the new sizes. Their line height is the scale's,
    /// and an editor still laying lines out at the old one draws them over each
    /// other.
    fn poke_editors(&mut self, cx: &mut Context<Self>) {
        let ms = self.scale;
        let eds: Vec<_> = self.editors.values().cloned().collect();
        for ed in eds {
            ed.update(cx, |e, cx| e.set_scale(ms, cx));
        }
    }

    /// Hand the settings window the sizes again and ask it to repaint.
    ///
    /// It keeps its own `Metrics` so it can draw without reaching back on every
    /// row; the cost of that is this call, and a setter that forgets it leaves
    /// a window whose own text does not change when it changes everything else.
    /// Push what the settings window shows — NEXT TICK, not now.
    ///
    /// **A window may not be updated while it is being updated.** Most callers
    /// of this are settings callbacks: a language chip, a theme, a key. They
    /// run inside the settings window's own update, so reaching back into it
    /// with `WindowHandle::update` is the re-entrant update gpui refuses —
    /// and the `let _ =` on the result made it silent. The language changed
    /// everywhere except in the window that changed it, and the chip stayed on
    /// the old one.
    ///
    /// So the push is MARKED here and done from `pump`, which runs on the
    /// workspace and is inside nobody's update. Every caller then works, and
    /// no caller has to know which window it is standing in.
    fn poke_settings(&mut self, _cx: &mut Context<Self>) {
        self.settings_dirty = true;
    }

    fn flush_settings(&mut self, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.settings_dirty) {
            return;
        }
        let ms = self.scale;
        let look = self.appearance();
        let users: std::collections::BTreeMap<String, Vec<String>> = self
            .profile_users
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let facts = self.facts();
        let (wallet, said) = (self.wallet.clone(), self.wallet_said.take());
        let theme = self.theme.clone();
        if let Some(h) = self.settings_window.clone() {
            let _ = h.update(cx, |w, _, cx| {
                w.set_theme(theme, cx);
                w.set_scale(ms, cx);
                w.look_changed(look, cx);
                w.users_arrived(users, cx);
                w.facts_arrived(facts, cx);
                w.wallet_arrived(wallet, said, cx);
            });
        }
    }

    /// Put every placeholder in the chosen language.
    ///
    /// A placeholder is set when the field is BUILT, so it does not follow a
    /// language change on its own — the filter box stayed in English while the
    /// panel around it turned Bulgarian, which reads as a half-finished
    /// translation rather than as a field nobody re-labelled.
    fn relabel_inputs(&self, cx: &mut Context<Self>) {
        for (field, key) in [
            (&self.filter, "panel.filter"),
            (&self.history_filter, "panel.search_history"),
            (&self.audit_filter, "panel.search_audit"),
        ] {
            let text = self.lang.tr(key);
            field.update(cx, |i, cx| i.set_placeholder(text, cx));
        }
    }

    /// Every text field in the window, so a theme change reaches all of them.
    /// How many live fields there are, for the diagnostic.
    ///
    /// A number instead of a description: the list below is kept by hand, and
    /// the one time a field was left out of it that field wore the old palette
    /// on a light theme while everything around it changed.
    pub fn input_count(&self) -> usize {
        self.all_inputs().len()
    }

    /// Every live field, so a theme change reaches all of them.
    ///
    /// This list is kept BY HAND and that is its weakness: the theme filter was
    /// once added to the window and not added here, so on a light theme it
    /// stayed dark — the one field still wearing the old palette. Anything
    /// added below must be added here, and `--check-panels` prints the count so
    /// a disagreement shows up as a number rather than as somebody noticing.
    fn all_inputs(&self) -> Vec<Entity<TextInput>> {
        let mut out = vec![
            self.save_name.clone(),
            self.filter.clone(),
            self.console.clone(),
            self.export_path.clone(),
            self.history_filter.clone(),
            self.audit_filter.clone(),
            self.palette_input.clone(),
            self.board_name.clone(),
            self.tile_text.clone(),
            self.board_time_col.clone(),
            self.board_time_from.clone(),
            self.board_time_to.clone(),
        ];
        out.extend(self.inputs.values().cloned());
        out
    }

    /// One icon, or a readable stand-in when the font has no such glyph.
    ///
    /// A missing glyph draws an empty rectangle, and a rectangle is read as a
    /// badly-sized icon rather than as a missing one. A letter says what the
    /// button is; a box says nothing.
    fn ic(&self, glyph: &'static str) -> SharedString {
        let ch = glyph.chars().next().unwrap_or(' ');
        if !self.missing_glyphs.contains(&ch) {
            return SharedString::from(glyph);
        }
        let fallback = GLYPHS
            .iter()
            .find(|(g, _)| *g == glyph)
            .map(|(_, f)| *f)
            .unwrap_or("?");
        SharedString::from(fallback)
    }

    /// A SMALL icon, for the places one sits beside a line of text.
    ///
    /// The same fixed box as the rail's, scaled to the text it stands next to:
    /// the point is not the size, it is that every glyph gets the same square,
    /// so a tree of tables and views does not look like a tree of two sizes.
    fn icon_inline(&self, glyph: &'static str, colour: Rgba) -> gpui::Div {
        self.icon_at(glyph, colour, self.scale.small())
    }

    /// The mark that says whether a thing is open.
    ///
    /// Down when it is, right when it is not — which is the one convention
    /// every tree in the world shares, so it needs no label.
    fn caret(&self, open: bool) -> gpui::Div {
        self.icon_at(
            if open { "\u{f0d7}" } else { "\u{f0da}" },
            self.t().muted(),
            self.scale.small(),
        )
    }

    /// An icon beside text of a GIVEN size, drawn to match it.
    ///
    /// The size is passed rather than assumed because these sit in rows drawn
    /// at `small` and in rows drawn at `body`, and an icon that is right in
    /// one is wrong in the other. `icon_beside` does the optical correction —
    /// see `metrics.rs`.
    fn icon_at(&self, glyph: &'static str, colour: Rgba, text: gpui::Pixels) -> gpui::Div {
        let size = self.scale.icon_beside(text);
        let box_w = (f32::from(size) * 1.25).round();
        div()
            .flex()
            .items_center()
            .justify_center()
            .flex_none()
            .w(px(box_w))
            .h(px(box_w))
            .line_height(px(box_w))
            .font_family(self.icon_family.clone())
            .text_size(size)
            .text_color(colour)
            .child(self.ic(glyph))
    }

    /// A "copy this" control.
    ///
    /// GPUI has no selectable text, so a value somebody can SEE and cannot TAKE
    /// is half useless — and taking a piece of JSON and putting it somewhere
    /// else is most of what the JSON view is for. Until there is selection,
    /// this is the way out.
    fn copy_el(
        &self,
        id: String,
        what: String,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let (t, ms) = (self.t(), self.scale);
        div()
            .id(SharedString::from(id))
            .flex_none()
            .px_1()
            .cursor_pointer()
            .hover(|d| d.bg(t.hover_mark()))
            .text_size(ms.tiny())
            .text_color(t.accent())
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(what.clone()));
                this.toast(this.tr("toast.copied").to_string(), false);
                cx.notify();
            }))
    }

    /// A row ACTION: the pencil that edits, the cross that closes.
    ///
    /// Drawn at the icon scale rather than at a text step. These were `tiny` and
    /// `small`, which on a palette with a quiet accent came out nearly invisible
    /// in a narrow row — and an action nobody can see is an action nobody knows
    /// is there.
    ///
    /// Two further things it fixes: the colour is the ordinary foreground, so it
    /// is visible WITHOUT hovering (hover brightens it rather than revealing
    /// it), and the clickable square is bigger than the glyph, because a target
    /// the size of its own drawing is a target people miss.
    /// ONE ACTION ON A ROW, as a glyph with its sentence on hover.
    ///
    /// The words are in the catalogue and the glyph is not a decoration: a
    /// row that carries three of these carries them on every row, so what is
    /// spent on them is spent down the whole view.
    ///
    /// `occlude`, every one of them: the row underneath opens and closes the
    /// record, and without it the click passed through and the actions were
    /// three more places to toggle it.
    fn row_action(
        &self,
        id: String,
        glyph: &'static str,
        key: &'static str,
        colour: Rgba,
        click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(SharedString::from(id))
            .flex_none()
            .cursor_pointer()
            .occlude()
            .tooltip(self.tip(key, None))
            .hover(|d| d.bg(self.t().hover_mark()))
            .child(self.action_tight(glyph, colour))
            .on_click(click)
    }

    /// A TICK that can be pressed. One definition, because the form draws one
    /// per flag and one per flag of every row, and two drawings of a tick
    /// are two chances for them to disagree about what "on" looks like.
    fn tick_el(
        &self,
        id: String,
        on: bool,
        click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        let (t, ms) = (self.t(), self.scale);
        div()
            .id(SharedString::from(id))
            .px_1()
            .flex_none()
            .cursor_pointer()
            .text_size(ms.small())
            .text_color(if on { t.accent() } else { t.muted() })
            .child(if on { "\u{f14a}" } else { "\u{f0c8}" })
            .on_click(click)
    }

    /// `action_el`, in a box as narrow as the glyph allows.
    ///
    /// For a row where every pixel is contested. In the tab strip the cross in
    /// its full target square took as much room as three letters of the name,
    /// and with twenty tabs open the name is all there is.
    fn action_tight(&self, glyph: &'static str, colour: Rgba) -> gpui::Div {
        let ms = self.scale;
        let box_w = ms.action_box() * 0.62;
        div()
            .flex()
            .items_center()
            .justify_center()
            .flex_none()
            .w(px(box_w))
            .h(px(box_w))
            .line_height(px(box_w))
            .font_family(self.icon_family.clone())
            .text_size(ms.icon_beside(ms.action()))
            .text_color(colour)
            .child(self.ic(glyph))
    }

    fn action_el(&self, glyph: &'static str, colour: Rgba) -> gpui::Div {
        let ms = self.scale;
        div()
            .flex()
            .items_center()
            .justify_center()
            .flex_none()
            .w(px(ms.action_box()))
            .h(px(ms.action_box()))
            .line_height(px(ms.action_box()))
            .font_family(self.icon_family.clone())
            .text_size(ms.icon_beside(ms.action()))
            .text_color(colour)
            .child(self.ic(glyph))
    }

    /// An icon in a fixed square, centred both ways.
    ///
    /// The reported complaint, and its cause: Font Awesome's glyphs are drawn
    /// at different widths and ink heights, so six of them at one point size,
    /// each sitting on a text baseline, come out visibly different sizes. In a
    /// box of its own, centred, what differs is only the drawing inside it.
    fn icon_el(&self, glyph: &'static str, colour: Rgba) -> gpui::Div {
        let ms = self.scale;
        div()
            .flex()
            .items_center()
            .justify_center()
            .flex_none()
            .w(px(ms.icon_box()))
            .h(px(ms.icon_box()))
            // The line box is the square, so the glyph is centred on the box
            // and not hung off a text baseline.
            .line_height(px(ms.icon_box()))
            // The ICON font, which is not the text font: chosen for having the
            // glyphs and drawing them at one width.
            .font_family(self.icon_family.clone())
            .text_size(ms.icon())
            .text_color(colour)
            .child(self.ic(glyph))
    }

    /// A field, at the size of whatever it stands among.
    ///
    /// A field had no size of its own, so it inherited the window's root size
    /// and came out the same everywhere — which in a narrow panel is bigger
    /// than the rows beside it. The placeholder is drawn at the field's size,
    /// the same as the value, so what a field says before anything is typed is
    /// the size of what it will say after. The placeholder is the LESS
    /// important of the two, not the more; the difference between them is
    /// carried by the colour.
    ///
    /// The height follows too — the element asks for one line box — so a field
    /// in a panel is a panel-sized field.
    fn field<E: IntoElement>(&self, size: gpui::Pixels, el: E) -> gpui::Div {
        div().text_size(size).child(el)
    }

    /// A tip for a control that is only an icon.
    ///
    /// Takes the catalogue KEY, not a sentence: the words are the ones the
    /// panel already calls itself, so a translation reaches both at once.
    fn tip(
        &self,
        key: &str,
        shortcut: Option<&'static str>,
    ) -> impl Fn(&mut gpui::Window, &mut gpui::App) -> gpui::AnyView + 'static {
        crate::tip::Tip::build(self.lang.tr(key), shortcut, self.theme.clone(), self.scale)
    }

    /// One phrase of the interface, in the chosen language.
    fn tr(&self, key: &str) -> SharedString {
        SharedString::from(self.lang.tr(key))
    }

    fn t(&self) -> &Theme {
        &self.theme
    }

    /// A label in the muted ink, which is most of the chrome.
    fn small(&self, text: impl Into<SharedString>, colour: Rgba) -> impl IntoElement {
        div().text_size(self.scale.small()).text_color(colour).child(text.into())
    }

    /// The scrolling part of a panel: everything above it (a heading, a search
    /// box, a reload link) stays put, and the rows move under it.
    ///
    /// `min_h_0` is the half that is easy to leave out: without it a flex child
    /// refuses to shrink below its content, so a long list pushes the heading
    /// and the search box off the top instead of scrolling beneath them.
    /// A panel body that does NOT scroll, for the case where something inside
    /// it does instead.
    fn panel_column(&self, id: &'static str) -> gpui::Stateful<gpui::Div> {
        div().id(id).flex().flex_col().flex_1().min_h_0().w_full().overflow_hidden()
    }

    fn panel_list(&self, id: &'static str) -> crate::widgets::Scroll {
        crate::widgets::scroll(id)
    }

    /// One line of free text that must not escape its panel: it ends in an
    /// ellipsis at the panel's edge rather than running over the result area.
    ///
    /// NO `min_w_0` here, and that is the whole lesson of this helper. `min_w_0`
    /// says "you may shrink to nothing", which is right for a flex ITEM sitting
    /// beside a fixed-width sibling and wrong for the text itself: the first
    /// version put it here, every metadata line computed to zero width, and the
    /// panel rendered a column of bare ellipses. The permission to shrink goes
    /// on the wrapper; the text takes the width it is given and cuts itself to
    /// fit.
    /// `w` is a real width in pixels, not `w_full`, and the comment on
    /// `Metrics::line_w` says why: GPUI draws the ellipsis only when the text
    /// was measured against a definite width, and a percentage inside a flex
    /// chain is not one. With `w_full` the text was clipped at the panel's edge
    /// mid-glyph and the `…` never appeared.
    /// A [`line`] for a slot in a flex ROW.
    ///
    /// The extra wrapper is not decoration. A flex item is measured by the flex
    /// algorithm before its own width is settled, and the text inside it is
    /// sized against that measurement — so a `line` placed straight into a row
    /// gets clipped at the slot's edge with no ellipsis, while the same `line`
    /// as a block child of a block truncates correctly. The wrapper is the
    /// block.
    /// Would this text be CUT at this width?
    ///
    /// The whole point of the tooltip is that it appears where something is
    /// hidden and nowhere else. The margin leans toward "it fits", because a
    /// tip on a line that was never truncated is noise on every row.
    fn cut(&self, text: &str, size: gpui::Pixels, w: f32) -> bool {
        let chars = text.chars().count() as f32;
        chars * self.char_ratio * f32::from(size) > w * 1.02
    }

    /// `line_in`, with the full text on hover WHEN it is cut.
    fn line_tip(
        &self,
        text: impl Into<SharedString>,
        size: gpui::Pixels,
        colour: Rgba,
        w: f32,
        id: impl Into<SharedString>,
    ) -> gpui::AnyElement {
        let text: SharedString = text.into();
        if !self.cut(&text, size, w) {
            return self.line_in(text, size, colour, w).into_any_element();
        }
        let full = text.to_string();
        div()
            .id(id.into())
            .flex_none()
            .w(px(w))
            .overflow_hidden()
            .tooltip(crate::tip::Tip::build(full, None, self.theme.clone(), self.scale))
            .child(self.line(text, size, colour, w))
            .into_any_element()
    }

    /// A NAME THAT GIVES WAY, for a row with marks after it.
    ///
    /// `line_in` is given a width worked out by subtracting guesses from the
    /// panel's — the icon, the gaps, the type, the word "key", the reference
    /// arrow — and every guess was a number nobody could check. The first one
    /// was short by about a word, so `key` and `unique` were cut off at the
    /// panel's edge while the names beside them had room to spare.
    ///
    /// Taking the slack and shrinking first is the same statement made to the
    /// layout instead of to arithmetic, and it stays right when a mark is
    /// added or the panel is dragged.
    fn line_flex(&self, text: impl Into<SharedString>, size: gpui::Pixels, colour: Rgba) -> impl IntoElement {
        div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .truncate()
            .text_size(size)
            .text_color(colour)
            .child(text.into())
    }

    fn line_in(&self, text: impl Into<SharedString>, size: gpui::Pixels, colour: Rgba, w: f32) -> impl IntoElement {
        div()
            .flex_none()
            .w(px(w))
            .overflow_hidden()
            .child(self.line(text, size, colour, w))
    }

    fn line(&self, text: impl Into<SharedString>, size: gpui::Pixels, colour: Rgba, w: f32) -> impl IntoElement {
        div()
            .w(px(w))
            .flex_none()
            .truncate()
            .text_size(size)
            .text_color(colour)
            .child(text.into())
    }

    /// Nothing to show, said as a sentence and a hint.
    ///
    /// Centred, quiet, and ALWAYS BOTH: a panel that says "no connections" and
    /// stops leaves somebody looking for the button; one that says nothing at
    /// all is indistinguishable from one that failed to load.
    fn empty_state(&self, title: &str, hint: &str) -> impl IntoElement {
        let (t, ms) = (self.t(), self.scale);
        div()
            .flex()
            .flex_col()
            .w_full()
            .items_center()
            .justify_center()
            .gap_1()
            .px_3()
            .py_3()
            .child(
                div()
                    .text_size(ms.body())
                    .text_color(t.muted())
                    .child(self.tr(title)),
            )
            .child(
                div()
                    .text_size(ms.small())
                    .text_color(t.disabled())
                    .child(self.tr(hint)),
            )
    }

    fn section(&self, text: &str) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .text_size(self.scale.tiny())
            .text_color(self.t().title())
            .child(SharedString::from(text.to_uppercase()))
    }

    /// A heading that also DIVIDES: a rule above it and a shaded strip.
    ///
    /// For the second half of a panel that holds two. Tasks above and the log
    /// below were two lists of rows in one column with nothing between them —
    /// so where one ended and the other began was a question answered by
    /// reading, and a reader who did not read it saw one list that changed
    /// subject halfway down.
    fn divider_section(&self, text: &str) -> impl IntoElement {
        let t = self.t();
        div()
            .w_full()
            .px_2()
            .py_1()
            .bg(t.header_bg())
            .border_t_1()
            .border_color(t.border())
            .text_size(self.scale.tiny())
            .text_color(t.header_fg())
            .child(SharedString::from(text.to_uppercase()))
    }

    fn rail_el(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.t();
        let ms = self.scale;
        // The width comes OFF the icon, so a bigger icon widens the rail by
        // itself. A second number here would be a second place to set the same
        // thing, and the two would drift.
        let mut col = div()
            .flex()
            .flex_col()
            .items_center()
            .w(px(ms.rail_w()))
            .flex_none()
            .h_full()
            .bg(t.status())
            .border_r_1()
            .border_color(t.border())
            .py_2()
            // Spaced, so six of them read as six BUTTONS. Touching vertically,
            // they read as one column of marks.
            .gap(px(ms.rail_gap()));
        // The settings are NOT in this run. The other five change what the
        // panel shows; settings is not a view onto data, and putting it in the
        // same column says it is. It goes to the bottom, after a gap and a
        // rule, and it opens a window rather than taking the panel over.
        for mode in [
            Rail::Connections,
            Rail::Instance,
            Rail::History,
            Rail::Audit,
            Rail::Tasks,
            Rail::Scripts,
        ] {
            let on = self.rail == mode;
            col = col.child(
                div()
                    .id(SharedString::from(mode.label()))
                    .flex()
                    .items_center()
                    .justify_center()
                    .w_full()
                    .h(px(ms.rail_h()))
                    // The chosen one says so twice: a filled background AND a
                    // bar down its leading edge. One of the two alone was
                    // invisible on a palette whose surfaces sit 1.06 apart —
                    // which is most of them. The bar is now three pixels and
                    // full height, because at two on a narrow rail neither mark
                    // could be read.
                    .when(on, |d| d.bg(t.selected_mark()).border_l_3().border_color(t.accent()))
                    .when(!on, |d| d.border_l_3().border_color(t.status()))
                    // The buttons touch, so the hover has to be what says where
                    // one ends: it fills exactly one button's height.
                    .hover(|d| d.bg(t.hover_mark()))
                    .cursor_pointer()
                    // The name of the panel, from the same catalogue key its own
                    // heading uses — a rail of glyphs is otherwise learned only
                    // by pressing all six.
                    .tooltip(self.tip(mode.key(), None))
                    // In a box of its own, centred both ways, so the six glyphs
                    // come out the same optical size whatever the font draws.
                    .child(self.icon_el(mode.glyph(), if on { t.accent() } else { t.muted() }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        // The SAME button again folds the panel away. A rail
                        // where every button only ever opens something gives no
                        // way to get the room back except a keystroke somebody
                        // has to know about.
                        if this.rail == mode && !this.panel_hidden {
                            this.panel_hidden = true;
                            this.remember();
                            cx.notify();
                            return;
                        }
                        this.panel_hidden = false;
                        this.rail = mode;
                        // The log is read here, so the count beside the task
                        // total goes back to nothing.
                        if mode == Rail::Tasks {
                            this.log_unread = 0;
                        }
                        if mode == Rail::History && this.history.is_empty() {
                            this.ask(Pending::History, "store.history.list", json!({ "limit": 200 }));
                        }
                        if mode == Rail::Audit && this.audit.is_empty() {
                            this.ask(Pending::Audit, "store.audit.list", json!({ "limit": 300 }));
                        }
                        // Opening the panel is the request. Closing it is why
                        // nothing asks again.
                        if mode == Rail::Instance {
                            this.ask_metrics();
                        }
                        this.remember();
                        cx.notify();
                    })),
            );
        }
        // Pushed to the bottom, with a rule above it. It opens the settings
        // WINDOW: a panel is a narrow column, and the things that belong in
        // settings — tunnels, proxies, hooks, drivers, MCP policies — are lists
        // beside detail, which is a shape a column cannot hold. That narrowness
        // is what the whole of today's trouble was about.
        col = col.child(div().flex_1());
        col = col.child(
            div()
                .w_full()
                .h(px(1.0))
                .flex_none()
                .bg(t.border()),
        );
        col.child(
            div()
                .id("rail-settings")
                .flex()
                .items_center()
                .justify_center()
                .w_full()
                .h(px(ms.rail_h()))
                .flex_none()
                .border_l_3()
                .border_color(t.status())
                .hover(|d| d.bg(t.hover_mark()))
                .cursor_pointer()
                .tooltip(self.tip("rail.settings", None))
                .child(self.icon_el("\u{f013}", t.muted()))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_settings(cx);
                })),
        )
    }

    fn panel_el(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.t();
        let ms = self.scale;
        let mut panel = div()
            .flex()
            .flex_col()
            .w(px(ms.panel_w()))
            .flex_none()
            .h_full()
            // Nothing in a panel may paint outside its column. Set HERE rather
            // than on each row, so it holds for the panels not written yet: a
            // long path or a long statement leaking over the result area is a
            // bug per panel if the rule lives in the rows, and impossible if it
            // lives in the container.
            .overflow_hidden()
            // The leading for everything in here, set ONCE on the container
            // rather than per row. A line box the size of the text leaves
            // nothing below the baseline, and the tails of `p`, `y` and `д` are
            // drawn below it — which is why they were meeting the bottom edge
            // and being cut. Inherited, so a row written later cannot forget.
            .line_height(ms.line_h())
            .bg(t.panel())
            .border_r_1()
            .border_color(t.border());

        match self.rail {
            Rail::Scripts => {
                panel = panel.child(self.section(self.lang.tr("rail.scripts")));
                panel = panel.child(
                    div().px_2().py_1().child(
                        btn(t, ms, "script-new", self.lang.tr("script.new"), Btn::Secondary)
                            .on_click(cx.listener(|this, _, _, cx| this.new_script_tab(cx))),
                    ),
                );
                if self.scripts.is_empty() {
                    // Two DIFFERENT lines: the empty state says what is
                    // missing and then what to do about it, and passing one
                    // key twice printed "No saved scripts yet." under itself.
                    return panel.child(self.empty_state("script.none", "script.none_hint"));
                }
                // A LIST OF ITS OWN, which scrolls: a connection with thirty
                // scripts is thirty rows, and rows added straight to the panel
                // are squeezed by `h_full` + `overflow_hidden` with no scroll
                // to save them.
                let mut list = self.panel_list("scripts-list");
                for sc in self.scripts.clone() {
                    let name = sc.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    let conn = sc.get("conn").and_then(Value::as_str).unwrap_or("").to_string();
                    let lang = sc.get("lang").and_then(Value::as_str).unwrap_or("bash").to_string();
                    let body = sc.get("body").and_then(Value::as_str).unwrap_or("").to_string();
                    // WHOSE it is. A global script shows up in every
                    // connection's list, and opening one without knowing that
                    // is how somebody edits the shared copy by accident.
                    let whose = if conn.is_empty() {
                        self.lang.tr("script.global").to_string()
                    } else {
                        conn.clone()
                    };
                    let open = (name.clone(), lang.clone(), conn.clone(), body.clone());
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("sc-{conn}-{name}")))
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py(px(1.0))
                            .cursor_pointer()
                            .hover(|d| d.bg(t.hover_mark()))
                            .child(self.icon_inline("\u{f120}", t.muted()))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(ms.small())
                                    .child(SharedString::from(name.clone())),
                            )
                            .child(self.small(format!("{lang} \u{b7} {whose}"), t.muted()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let (n, l, c, b) = open.clone();
                                this.open_script_tab(n, l, c, b, cx);
                            })),
                    );
                }
                // RETURNS ITS OWN LIST. Without this the match falls through
                // and the connections panel is drawn underneath — which is
                // exactly what `--check-panels` was written to catch after
                // Settings did the same thing, and what it then failed to
                // catch here because it prints a sentence somebody has to
                // compare by eye.
                return panel.child(list);
            }
            Rail::Instance => {
                let who = self.metrics_conn.clone().unwrap_or_else(|| "nothing connected".into());
                panel = panel.child(self.section(&format!("{} \u{2014} {who}", self.tr("ui.instance"))));

                // How often, said plainly and chosen explicitly. "off" is the
                // default because repeating a statistics query against
                // somebody else\u{2019}s production database is their decision.
                let mut rate = div().flex().items_center().gap_1().px_2().py_1();
                rate = rate.child(self.small(self.tr("ui.read_every"), t.muted()));
                for (label, every) in [
                    ("off", None),
                    ("2s", Some(Duration::from_secs(2))),
                    ("10s", Some(Duration::from_secs(10))),
                    ("60s", Some(Duration::from_secs(60))),
                ] {
                    let on = self.metrics_every == every;
                    rate = rate.child(
                        chip(t, ms, format!("rate-{label}"), label, on)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.metrics_every = every;
                                cx.notify();
                            })),
                    );
                }
                rate = rate.child(
                    btn(t, ms, "metrics-now", "\u{f021} now", Btn::Link)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.ask_metrics();
                            cx.notify();
                        })),
                );
                panel = panel.child(rate);

                if let Some(at) = self.metrics_at {
                    panel = panel.child(div().px_2().child(self.small(
                        format!("read {} ago", fmt_duration(at.elapsed())),
                        t.muted(),
                    )));
                }
                // WHAT THIS DRIVER CAN SAY, before anything it did say. A
                // driver with no metrics says so once, in the voice of a
                // fact.
                let reports = self
                    .metrics_conn
                    .as_deref()
                    .and_then(|c| self.live(c))
                    .and_then(|l| self.meta(&l.driver).map(|m| (l.driver.clone(), m.caps.metrics)));
                if let Some((driver, false)) = &reports {
                    panel = panel.child(div().px_2().child(self.small(
                        format!(
                            "{} {}",
                            driver,
                            self.lang.tr("instance.no_metrics")
                        ),
                        t.muted(),
                    )));
                }
                if let Some(e) = &self.metrics_error {
                    panel = panel.child(div().px_2().child(self.small(e.clone(), t.error())));
                }

                // Before the first read it drew an empty column under a
                // heading, which reads as a server that answered nothing
                // rather than as one nobody has asked yet.
                // The LIVE VIEWS this driver offers, above the numbers: a
                // metric says the server has 212 connections, and this says
                // whose they are. Which views exist is the DRIVER's answer —
                // `pg_stat_activity`, `SHOW PROCESSLIST`, `currentOp` and
                // `CLIENT LIST` have nothing in common and a client that
                // guessed would ask for one that is not there.
                let views = self
                    .metrics_conn
                    .as_deref()
                    .and_then(|c| self.live(c))
                    .and_then(|l| self.meta(&l.driver))
                    .map(|m| m.inspectors.clone())
                    .unwrap_or_default();
                if !views.is_empty() {
                    let mut row = div().flex().flex_wrap().items_center().gap_1().px_2().py_1();
                    for v in &views {
                        let on = self.inspecting.as_deref() == Some(v.name.as_str());
                        let name = v.name.clone();
                        row = row.child(
                            chip(t, ms, format!("insp-{}", v.name), v.label.clone(), on).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    // Pressing the one that is open CLOSES it:
                                    // a table of sessions is tall, and the
                                    // numbers below it are why somebody opened
                                    // the panel.
                                    if this.inspecting.as_deref() == Some(name.as_str()) {
                                        this.inspecting = None;
                                        this.inspected = None;
                                    } else {
                                        this.inspect(&name);
                                    }
                                    cx.notify();
                                }),
                            ),
                        );
                    }
                    panel = panel.child(row);
                }
                // AN OPEN VIEW OWNS THE REST OF THE PANEL.
                //
                // It did not: the metrics drew their own list under it, and
                // two `flex_1` children share the height — so a table of
                // thirty sessions got half the panel and the empty state for
                // metrics got the other half, which is the blank space below
                // the list. The numbers are below the view only when there is
                // no view.
                if let Some(name) = self.inspecting.clone() {
                    return self.inspect_el(panel, &name, &views, cx);
                }
                if self.metrics.is_empty() && self.metrics_error.is_none() {
                    return panel.child(self.empty_state("empty.instance", "empty.instance_hint"));
                }
                let mut group = String::new();
                let mut list = self.panel_list("instance-list");
                for row in &self.metrics {
                    if row.group != group {
                        group = row.group.clone();
                        list = list.child(self.section(&group));
                    }
                    list = list.child(
                        div()
                            .flex()
                            .items_center()
                            .w_full()
                            .min_w_0()
                            .gap_2()
                            .justify_between()
                            .px_2()
                            .py(px(1.0))
                            // The NAME gives way first: a server that answers
                            // with a long path or a long version string is
                            // answering with the part worth reading.
                            .child(self.line_flex(row.name.clone(), ms.small(), t.muted()))
                            .child(self.line_in(row.value.clone(), ms.small(), t.fg(), ms.base() * 9.0)),
                    );
                }
                return panel.child(list);
            }
            Rail::History => {
                panel = panel.child(
                    btn(t, ms, "history-reload", format!("{}  {}", "\u{f021}", self.lang.tr("panel.reload_history")), Btn::Link)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.ask(Pending::History, "store.history.list", json!({ "limit": 200 }));
                            cx.notify();
                        })),
                );
                panel = panel.child(div().px_2().py_1().child(self.field(ms.small(), self.history_filter.clone())));
                let needle = self.history_filter.read(cx).text().to_string();
                let shown: Vec<&HistoryRow> = self
                    .history
                    .iter()
                    .filter(|h| {
                        needle.is_empty()
                            || fuzzy_score(&h.statement, &needle).is_some()
                            || h.conn
                                .as_deref()
                                .map_or(false, |c| fuzzy_score(c, &needle).is_some())
                    })
                    .collect();
                panel = panel.child(self.section(&if needle.is_empty() {
                    format!("History ({})", self.history.len())
                } else {
                    format!("History ({} of {})", shown.len(), self.history.len())
                }));
                if shown.is_empty() {
                    if self.history.is_empty() {
                        return panel.child(self.empty_state("empty.history", "panel.reload_history"));
                    }
                    panel = panel.child(div().px_2().child(self.small(
                        self.lang.tr("panel.nothing_matches"),
                        t.muted(),
                    )));
                }
                let mut list = self.panel_list("history-list");
                for h in shown.into_iter().take(300) {
                    let failed = h.state.as_deref() == Some("failed");
                    let conn = h.conn.clone().unwrap_or_default();
                    let stmt = h.statement.clone();
                    // One line, with the newlines flattened. The ellipsis comes
                    // from the layout, not from a character count: 70 characters
                    // of a wide font is wider than the panel.
                    let one: String = stmt.replace('\n', " ");
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("hist-{}", h.id)))
                            .flex()
                            .flex_col()
                            .w_full()
                            .overflow_hidden()
                            .px_2()
                            .py(px(2.0))
                            .cursor_pointer()
                            .hover(|d| d.bg(t.hover_mark()))
                            .child(self.line_tip(
                                one,
                                ms.small(),
                                if failed { t.error() } else { t.fg() },
                                ms.line_w(),
                                format!("hist-s-{}", h.id),
                            ))
                            .child(self.line(
                                format!(
                                    "{} · {} ms{}",
                                    if conn.is_empty() { "—".into() } else { conn.clone() },
                                    h.ms.unwrap_or(0),
                                    h.rows.map(|r| format!(" · {r} row(s)")).unwrap_or_default()
                                ),
                                ms.small(),
                                t.muted(),
                                ms.line_w(),
                            ))
                            // One click LOADS it; two RUN it. A single click
                            // used to run, so a history of writes meant a
                            // click in a list repeated a write.
                            .on_click(cx.listener({
                                let (c, s) = (conn.clone(), stmt.clone());
                                move |this, ev: &gpui::ClickEvent, _, cx| {
                                    let title = crate::workspace::draft_title(&s);
                                    this.open_sql(&c, &title, &s, cx);
                                    if ev.click_count() >= 2 {
                                        if let Some(tb) = this.tabs.get(this.active) {
                                            let id = tb.id;
                                            this.run_tab(id, cx);
                                        }
                                    }
                                    cx.notify();
                                }
                            })),
                    );
                }
                return panel.child(list);
            }
            Rail::Audit => {
                panel = panel.child(
                    btn(t, ms, "audit-reload", format!("{}  {}", "\u{f021}", self.lang.tr("panel.reload_audit")), Btn::Link)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.ask(Pending::Audit, "store.audit.list", json!({ "limit": 300 }));
                            cx.notify();
                        })),
                );
                panel = panel.child(div().px_2().py_1().child(self.field(ms.small(), self.audit_filter.clone())));
                let needle = self.audit_filter.read(cx).text().to_string();
                let shown: Vec<&AuditRow> = self
                    .audit
                    .iter()
                    .filter(|a| {
                        needle.is_empty()
                            || fuzzy_score(&a.statement, &needle).is_some()
                            || fuzzy_score(&a.outcome, &needle).is_some()
                            || fuzzy_score(&a.path, &needle).is_some()
                            || a.conn.as_deref().map_or(false, |c| fuzzy_score(c, &needle).is_some())
                            || a.reason.as_deref().map_or(false, |r| fuzzy_score(r, &needle).is_some())
                    })
                    .collect();
                let stopped = shown.iter().filter(|a| a.stopped()).count();
                panel = panel.child(self.section(&if needle.is_empty() {
                    format!("Audit ({}, {} stopped)", self.audit.len(), stopped)
                } else {
                    format!("Audit ({} of {})", shown.len(), self.audit.len())
                }));
                // WAITING FOR AN ANSWER, above the log. The audit panel is
                // where "what was stopped" is read, and an approval is the
                // same question before the fact rather than after it.
                if !self.approvals.is_empty() {
                    panel = panel.child(self.section(&format!(
                        "{} ({})",
                        self.lang.tr("approve.title"),
                        self.approvals.len()
                    )));
                    for a in self.approvals.clone().iter().take(20) {
                        let id = a.get("id").and_then(Value::as_i64).unwrap_or(0);
                        let stmt = a
                            .get("statement")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let who = a.get("asker").and_then(Value::as_str).unwrap_or("an agent");
                        let conn = a.get("conn").and_then(Value::as_str).unwrap_or("");
                        let why = a.get("reason").and_then(Value::as_str).unwrap_or("");
                        panel = panel.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .mx_2()
                                .mb_1()
                                .p_2()
                                .border_1()
                                .border_color(t.warning())
                                .child(self.small(format!("{who} \u{2192} {conn}"), t.muted()))
                                // The STATEMENT in full, wrapped: an approval
                                // about a statement nobody can read whole is an
                                // approval given blind.
                                .child(
                                    div()
                                        .text_size(ms.small())
                                        .text_color(t.fg())
                                        .child(SharedString::from(stmt)),
                                )
                                .children((!why.is_empty()).then(|| {
                                    self.small(why.to_string(), t.warning())
                                }))
                                .child(
                                    div()
                                        .flex()
                                        .gap_2()
                                        .child(
                                            btn(
                                                t,
                                                ms,
                                                format!("appr-yes-{id}"),
                                                self.tr("approve.yes"),
                                                Btn::Danger,
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.decide_approval(id, true);
                                                cx.notify();
                                            })),
                                        )
                                        .child(
                                            btn(
                                                t,
                                                ms,
                                                format!("appr-no-{id}"),
                                                self.tr("approve.no"),
                                                Btn::Secondary,
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.decide_approval(id, false);
                                                cx.notify();
                                            })),
                                        ),
                                ),
                        );
                    }
                    panel = panel.child(div().px_2().pb_1().child(
                        self.small(self.lang.tr("approve.note"), t.muted()),
                    ));
                }
                // Why a statement might be blank. The engine decides this, and a
                // reader who is not told reads the blank as a broken client.
                if self.audit_mode != "full" {
                    panel = panel.child(div().px_2().child(self.small(
                        if self.audit_mode == "shape" {
                            "this engine keeps only the SHAPE of a statement (LODE_AUDIT_STATEMENTS=shape)"
                        } else {
                            "this engine keeps no statement text (LODE_AUDIT_STATEMENTS=off)"
                        },
                        t.warning(),
                    )));
                }
                if shown.is_empty() {
                    if self.audit.is_empty() {
                        return panel.child(self.empty_state("empty.audit", "empty.audit_hint"));
                    }
                    panel = panel.child(div().px_2().child(self.small(
                        self.lang.tr("panel.nothing_matches"),
                        t.muted(),
                    )));
                }
                let mut list = self.panel_list("audit-list");
                for a in shown.into_iter().take(400) {
                    // Three outcomes, three colours, and `applied` is the quiet
                    // one: the rows worth finding are the ones that were stopped.
                    let colour = match a.outcome.as_str() {
                        "refused" => t.warning(),
                        "failed" => t.error(),
                        "cancelled" => t.muted(),
                        "connected" | "disconnected" => t.muted(),
                        _ => t.fg(),
                    };
                    let open = self.audit_open == Some(a.id);
                    let id = a.id;
                    // The record's LINES, as data — and the box's height from
                    // the count of them. It used to be two lines drawn into a
                    // box whose height was left to be inferred, and the
                    // inference came out at one: records overlapped, descenders
                    // were cut, and a hovered second line lay over its
                    // neighbour. `audit_parts` is tested, so the shape of this
                    // is checkable without a screen.
                    let parts = crate::workspace::audit_parts(&a, open);
                    let line_h = f32::from(ms.line_h());
                    let mut row = div()
                        .id(SharedString::from(format!("aud-{}", a.id)))
                        .flex()
                        .flex_col()
                        .w_full()
                        .flex_none()
                        .px_2()
                        .py(px(2.0))
                        // Space BETWEEN records, so thirty of them read as
                        // thirty things rather than as one block.
                        .mb(px(2.0))
                        .cursor_pointer()
                        .hover(|d| d.bg(t.hover_mark()));
                    // A closed record is exactly its lines; an open one is free
                    // to grow, because a wrapped reason is as tall as it needs.
                    if !open {
                        row = row.h(px(crate::workspace::audit_row_h(&parts, line_h, 2.0)));
                    }
                    for p in parts {
                        if p.wraps {
                            // The one place text WRAPS instead of being cut: a
                            // refusal shortened to fit is a refusal that has
                            // stopped explaining itself.
                            row = row.child(
                                div()
                                    .w(px(ms.line_w()))
                                    .flex_none()
                                    .px_1()
                                    .text_size(ms.small())
                                    .text_color(colour)
                                    .child(SharedString::from(p.text)),
                            );
                            continue;
                        }
                        match p.outcome {
                            // The first line: a fixed outcome column so every
                            // statement starts at the same edge, since a list
                            // scanned for what was STOPPED is scanned down one.
                            Some(outcome) => {
                                row = row.child(
                                    div()
                                        .flex()
                                        .flex_none()
                                        .h(px(line_h))
                                        .w(px(ms.line_w()))
                                        .gap_2()
                                        .child(
                                            div()
                                                .w(px(ms.outcome_w()))
                                                .flex_none()
                                                .whitespace_nowrap()
                                                .text_size(ms.tiny())
                                                .text_color(colour)
                                                .child(SharedString::from(outcome)),
                                        )
                                        .child(self.line_tip(
                                            p.text,
                                            ms.small(),
                                            t.fg(),
                                            ms.line_w() - ms.outcome_w() - 8.0,
                                            format!("aud-s-{}", a.id),
                                        )),
                                );
                            }
                            None => {
                                row = row.child(
                                    div().flex_none().h(px(line_h)).child(self.line_tip(
                                        p.text,
                                        ms.small(),
                                        t.muted(),
                                        ms.line_w(),
                                        format!("aud-m-{}", a.id),
                                    )),
                                );
                            }
                        }
                    }
                    list = list.child(row.on_click(cx.listener(move |this, _, _, cx| {
                        this.audit_open = if this.audit_open == Some(id) { None } else { Some(id) };
                        cx.notify();
                    })));
                }
                return panel.child(list);
            }
            Rail::Tasks => {
                panel = panel
                    .child(self.section(&format!("{} ({})", self.tr("rail.tasks"), self.tasks.len())));
                // It lived on the tasks strip, which the bottom drawer replaced.
                // The panel is where the whole list is, so it is where emptying
                // it belongs.
                if self.tasks.iter().any(|x| !x.running()) {
                    panel = panel.child(
                        div().px_2().py_1().child(
                            btn(t, ms, "clear-finished", self.tr("tasks.clear_finished"), Btn::Quiet)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_finished();
                                    cx.notify();
                                })),
                        ),
                    );
                }
                if self.tasks.is_empty() && self.log.is_empty() {
                    return panel.child(self.empty_state("empty.tasks", "empty.tasks_hint"));
                }
                let mut list = self.panel_list("tasks-list");
                for task in self.tasks.iter().rev().take(200) {
                    let (id, running, call) = (task.id, task.running(), task.call_id);
                    // The row, and — while it is running — a Stop on it. A list
                    // that shows a statement working and offers no way to stop
                    // it is a list of things to wait for; the tab it came from
                    // may not even be open any more.
                    let mut row = div()
                        .id(SharedString::from(format!("task-{id}")))
                        .w_full()
                        .overflow_hidden()
                        .px_2()
                        .py_1()
                        .flex()
                        .items_center()
                        .gap_2()
                        .cursor_pointer()
                        .hover(|d| d.bg(t.hover_mark()));
                    row = row.child(
                        div().flex_1().min_w_0().child(self.line(
                            format!("{} · {}", task.label, fmt_duration(task.duration())),
                            ms.small(),
                            if task.failed() { t.error() } else { t.muted() },
                            ms.line_w() - ms.base() * 3.0,
                        )),
                    );
                    if let (true, Some(call_id)) = (running, call) {
                        row = row.child(
                            div()
                                .id(SharedString::from(format!("stop-task-{id}")))
                                .flex_none()
                                .cursor_pointer()
                                .hover(|d| d.bg(t.hover_mark()))
                                .tooltip(self.tip("tip.stop_task", None))
                                .child(self.action_el("\u{f00d}", t.error()))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.ask(
                                        Pending::Ignore("cancel"),
                                        "query.cancel",
                                        json!({ "call_id": call_id }),
                                    );
                                    cx.notify();
                                })),
                        );
                    }
                    // A failure keeps its words. `Task::open` has always said a
                    // failed task starts expanded, and nothing ever drew the
                    // expansion, so the reason was kept and never shown.
                    let mut cell = div().w_full().flex().flex_col();
                    cell = cell.child(row.on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(t) = this.tasks.iter_mut().find(|t| t.id == id) {
                            t.open = !t.open;
                        }
                        cx.notify();
                    })));
                    if task.open {
                        if let Some(err) = task.error.clone() {
                            cell = cell.child(
                                div()
                                    .w_full()
                                    .px_2()
                                    .pb_1()
                                    .text_size(ms.tiny())
                                    .text_color(t.error())
                                    .child(SharedString::from(err)),
                            );
                        }
                    }
                    list = list.child(cell);
                }
                // The log, under the tasks. Everything the client learned and
                // had nowhere to say: a plaintext link, a classify it could not
                // run, a panel that failed to load.
                if !self.log.is_empty() {
                    panel = panel.child(list);
                    panel = panel.child(
                        self.divider_section(&format!("{} ({})", self.tr("panel.log"), self.log.len())),
                    );
                    let mut lines = self.panel_list("log-list");
                    for (level, text) in self.log.iter().rev().take(200) {
                        let colour = match level.as_str() {
                            "error" => t.error(),
                            "warn" => t.warning(),
                            _ => t.muted(),
                        };
                        lines = lines.child(
                            div().w_full().overflow_hidden().px_2().py(px(1.0)).child(self.line(
                                text.clone(),
                                ms.small(),
                                colour,
                                ms.line_w(),
                            )),
                        );
                    }
                    return panel.child(lines);
                }
                return panel.child(list);
            }
            Rail::Connections => {}
        }

        panel = panel.child(div().px_2().py_1().child(self.field(ms.small(), self.filter.clone())));
        panel = panel.child(
            btn(t, ms, "new-conn", format!("{}  {}", "\u{f067}", self.lang.tr("panel.new_connection")), Btn::Link)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_form(None, cx);
                    cx.notify();
                })),
        );
        let filter = self.filter.read(cx).text().to_string();
        let connected = self.conns.len();
        // The saved connections AND every open connection's schema below them:
        // one list, because a deep tree is exactly what pushes a heading off the
        // top of a panel that is not scrolling.
        let mut list = self.panel_list("connections-list");
        list = list.child(self.divider_section(&format!(
            "{} ({connected} {} · {} {})",
            self.lang.tr("panel.connections"),
            self.lang.tr("panel.connected"),
            self.saved.len().saturating_sub(connected),
            self.lang.tr("panel.idle")
        )));

        if self.saved.is_empty() {
            list = list.child(self.empty_state("empty.connections", "empty.connections_hint"));
        }
        // GROUPED, where somebody has filed them. The folder is the store's,
        // so the Neovim client and this one show the same arrangement — see
        // `store.connections.save`.
        let groups = crate::workspace::group_connections(&self.saved);
        let mut order: Vec<&SavedConnection> = Vec::new();
        for (group, names) in &groups {
            let shown: Vec<&SavedConnection> = names
                .iter()
                .filter_map(|n| self.saved.iter().find(|c| &c.name == n))
                .filter(|c| crate::workspace::matches_filter(&c.name, &filter))
                .collect();
            // A folder with nothing matching the filter is not drawn: a heading
            // over nothing is a folder that looks empty rather than filtered.
            if shown.is_empty() {
                continue;
            }
            if let Some(name) = group {
                let key = format!("group:{name}");
                let open = !self.shut_groups.contains(&key);
                list = list.child(
                    div()
                        .id(SharedString::from(key.clone()))
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_2()
                        .py(px(1.0))
                        .cursor_pointer()
                        .hover(|d| d.bg(t.hover_mark()))
                        .child(self.icon_inline(
                            if open { "\u{f0d7}" } else { "\u{f0da}" },
                            t.muted(),
                        ))
                        .child(self.small(
                            format!("{} ({})", name, shown.len()),
                            t.title(),
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.shut_groups.remove(&key) {
                                this.shut_groups.insert(key.clone());
                            }
                            this.remember();
                            cx.notify();
                        })),
                );
                if !open {
                    continue;
                }
            }
            order.extend(shown);
        }
        for c in order {
            let live = self.conns.iter().find(|l| l.name == c.name);
            let is_live = live.is_some();
            let is_front = self.tabs.get(self.active).map(|x| x.conn_name.as_str()) == Some(c.name.as_str());
            // The padlock, for an OPEN connection only: a saved connection that
            // is not connected has no transport yet, and a lock drawn over a
            // spec would be a promise about something that has not happened.
            let link = live.map(|l| crate::workspace::link_label(l.encrypted, l.tunneled));
            let name = c.name.clone();
            let name2 = c.name.clone();
            list = list.child(
                div()
                    .id(SharedString::from(format!("conn-{}", c.name)))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    // Tall enough for the text AND the action in it, derived
                    // rather than chosen — see `panel_row_h`.
                    .h(px(ms.panel_row_h()))
                    .cursor_pointer()
                    .hover(|d| d.bg(t.hover_mark()))
                    // The connection the TAB IN FRONT belongs to carries the
                    // accent edge; being connected is a filled background. Both
                    // were the same background before, so with four connections
                    // open nothing said which one the result on screen came
                    // from.
                    .when(is_live, |d| d.bg(t.selected_mark()))
                    .when(is_front, |d| d.border_l_2().border_color(t.accent()))
                    .when(!is_front, |d| {
                        d.border_l_2().border_color(gpui::transparent_black())
                    })
                    .child(
                        div()
                            // At `small`, not `tiny`: the dot is the one mark in
                            // this row that is read from across the screen.
                            .text_size(ms.small())
                            .text_color(if is_live { t.success() } else { t.muted() })
                            .child(SharedString::from(if is_live { "\u{f111}" } else { "\u{f10c}" })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.line_tip(
                            c.name.clone(),
                            ms.body(),
                            if is_live { t.fg() } else { t.muted() },
                            // The budget for the name: the driver's label, the
                            // pencil, the x, and the padlock when there is one.
                            ms.line_w() - ms.base() * if link.is_some() { 10.5 } else { 9.0 },
                            format!("cn-{}", c.name),
                        )),
                    )
                    .children(link.map(|l| {
                        div()
                            .id(SharedString::from(format!("lock-{}", c.name)))
                            .flex_none()
                            .text_size(ms.tiny())
                            // Red, not muted: a plaintext link is the one thing
                            // in this row somebody has to notice without
                            // hovering anything.
                            .text_color(if l.safe { t.muted() } else { t.error() })
                            .tooltip(self.tip(l.tip, None))
                            .child(SharedString::from(l.glyph))
                    }))
                    .child(div().flex_none().child(self.small(c.driver.clone(), t.muted())))
                    .child(
                        div()
                            .id(SharedString::from(format!("edit-{}", c.name)))
                            .flex_none()
                            .cursor_pointer()
                            // It was `tiny` and `muted` at the far edge, and
                            // went unfound: somebody who cannot see how to edit
                            // a connection concludes it cannot be edited. Now it
                            // is at the icon size, in the accent, and it lights
                            // up under the pointer.
                            .hover(|d| d.bg(t.hover_mark()))
                            .tooltip(self.tip("tip.edit_conn", None))
                            // The ordinary foreground, not the accent: on a
                            // palette with a quiet accent the pencil was barely
                            // separable from the panel it sat on.
                            .child(self.action_el("\u{f044}", t.fg()))
                            .on_click(cx.listener({
                                let (n, d, sp) = (c.name.clone(), c.driver.clone(), c.spec.clone());
                                move |this, _, _, cx| {
                                    this.open_form(Some((n.clone(), d.clone(), sp.clone())), cx);
                                    cx.notify();
                                }
                            })),
                    )
                    // Removing one was possible from nowhere at all: a
                    // connection added by mistake stayed in the list forever.
                    .child(
                        div()
                            .id(SharedString::from(format!("rm-{}", c.name)))
                            .flex_none()
                            .cursor_pointer()
                            .hover(|d| d.bg(t.hover_mark()))
                            .tooltip(self.tip("tip.remove_conn", None))
                            .child(self.action_el("\u{f00d}", t.muted()))
                            .on_click(cx.listener({
                                let n = c.name.clone();
                                move |this, _, _, cx| {
                                    // ASK, and ask the engine what would go with
                                    // it while the question is on screen.
                                    this.confirm_conn_rm = Some((n.clone(), None));
                                    this.ask(
                                        Pending::ConnQueryCount { name: n.clone() },
                                        "store.queries.list",
                                        json!({ "conn": n }),
                                    );
                                    cx.notify();
                                }
                            })),
                    )
                    // The RIGHT button offers everything this row can do, most
                    // of which had no control at all: rename by opening the
                    // window, remove from one small x, refresh from nowhere.
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener({
                            let (n, live) = (c.name.clone(), is_live);
                            // Folders are the store's, so an engine without the
                            // field cannot be asked for one.
                            let folders = self.hello.as_ref().map_or(false, |h| h.proto >= 16);
                            move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                this.open_menu(
                                    crate::menu::Target::Connection {
                                        name: n.clone(),
                                        live,
                                        folders,
                                    },
                                    ev.position,
                                    cx,
                                );
                            }
                        }),
                    )
                    // A double click was tried here and taken out again. The
                    // first click of a double click has already fired by the
                    // time the second arrives, so "open the settings" also
                    // connected or disconnected on the way — somebody reaching
                    // for the form got their connection toggled instead. A
                    // shortcut that does something else first is worse than no
                    // shortcut. The pencil and the palette are the two ways in.
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.conns.iter().any(|l| l.name == name) {
                            this.disconnect(&name);
                        } else {
                            this.connect(&name);
                        }
                        cx.notify();
                    })),
            );
            let _ = name2;

            // The question stands where the row is, with the count in it.
            if let Some((who, count)) = self.confirm_conn_rm.clone() {
                if who == c.name {
                    let why = self
                        .lang
                        .tr("conn.remove_ask")
                        .replace("{name}", &who)
                        .replace("{n}", &count.map(|n| n.to_string()).unwrap_or_else(|| "…".into()));
                    list = list.child(div().px_2().child(self.small(why, t.warning())));
                    let (yes, no) = (who.clone(), who.clone());
                    list = list.child(
                        div()
                            .flex()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .child(
                                btn(t, ms, format!("rm-yes-{who}"), self.tr("conn.remove_it"), Btn::Danger)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        // Disconnected first if it is open: an
                                        // engine connection outliving the saved
                                        // connection it came from is a session
                                        // nothing in the window can name.
                                        if this.conns.iter().any(|l| l.name == yes) {
                                            this.disconnect(&yes);
                                        }
                                        this.ask(
                                            Pending::ConnRemoved { name: yes.clone() },
                                            "store.connections.remove",
                                            json!({ "name": yes }),
                                        );
                                        this.confirm_conn_rm = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                btn(t, ms, format!("rm-no-{no}"), self.tr("conn.keep_it"), Btn::Quiet)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_conn_rm = None;
                                        cx.notify();
                                    })),
                            ),
                    );
                }
            }
        }

        // The schema of every open connection, each under its own heading, so
        // two connections can be browsed at once — which is why a tab carries
        // its connection.
        for live in &self.conns {
            // A RULE above the connection's name, not another quiet heading.
            //
            // Everything under it — its dashboards, its saved queries, its
            // schema — is headed the same way, so a column of six headings in
            // one weight said nothing about which of them starts a new
            // CONNECTION and which is a part of the one above. The name is
            // the only one of them that changes subject.
            list = list.child(self.divider_section(&live.name));
            if live.nodes.is_empty() {
                list = list.child(div().px_2().child(self.small(self.tr("panel.loading"), t.muted())));
            }
            if !live.charts.is_empty() {
                list = list.child(self.section(self.lang.tr("panel.saved_charts")));
                for c in &live.charts {
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("sc-{}-{}", live.name, c.name)))
                            .flex()
                            .items_center()
                            .gap_1()
                            .pl(px(ms.gutter()))
                            .pr_2()
                            .py(px(2.0))
                            .cursor_pointer()
                            .hover(|d| d.bg(t.hover_mark()))
                            .child(self.icon_inline("\u{f080}", t.accent()))
                            .child(self.line_in(c.name.clone(), ms.small(), t.fg(), ms.line_w() - ms.base() - 14.0))
                            .on_click(cx.listener({
                                let (cn, n, sql, m, k) = (
                                    live.name.clone(),
                                    c.name.clone(),
                                    c.sql.clone(),
                                    c.measure.clone(),
                                    c.kind.clone(),
                                );
                                move |this, _, _, cx| {
                                    this.open_chart(&cn, &n, &sql, &m, &k, cx);
                                    cx.notify();
                                }
                            }))
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener({
                                    let (cn, n) = (live.name.clone(), c.name.clone());
                                    move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                        this.open_menu(
                                            crate::menu::Target::Saved {
                                                conn: cn.clone(),
                                                name: n.clone(),
                                                kind: crate::menu::SavedKind::Chart,
                                            },
                                            ev.position,
                                            cx,
                                        );
                                    }
                                }),
                            ),
                    );
                }
            }
            // THE SCHEMA AS A PICTURE. One row, under the tree it is a
            // picture of: it answers "how does this fit together", which is
            // the question somebody has while looking at the tree and failing
            // to answer it from a list of names.
            list = list.child(
                div()
                    .id(SharedString::from(format!("diag-{}", live.name)))
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py(px(1.0))
                    .cursor_pointer()
                    .hover(|d| d.bg(t.hover_mark()))
                    .child(self.icon_inline("\u{f0e8}", t.muted()))
                    .child(self.small(self.lang.tr("panel.diagram"), t.fg()))
                    .on_click(cx.listener({
                        let cn = live.name.clone();
                        move |this, _, _, cx| this.open_diagram(&cn, cx)
                    })),
            );
            // Dashboards come before the saved charts, because a board is what
            // somebody opens and a chart is what a board is made of.
            list = list.child(self.section(self.lang.tr("panel.dashboards")));
            list = list.child(
                div()
                    .id(SharedString::from(format!("nb-{}", live.name)))
                    .flex()
                    .items_center()
                    .gap_1()
                    .pl(px(ms.gutter()))
                    .pr_2()
                    .py(px(2.0))
                    .cursor_pointer()
                    .hover(|d| d.bg(t.hover_mark()))
                    .tooltip(self.tip("tip.new_board", None))
                    .child(self.icon_inline("\u{f067}", t.accent()))
                    .child(self.line_in(self.tr("panel.new_dashboard"), ms.small(), t.accent(), ms.line_w() - ms.base() - 14.0))
                    .on_click(cx.listener({
                        let cn = live.name.clone();
                        move |this, _, _, cx| {
                            this.open_board(&cn, "", cx);
                        }
                    })),
            );
            for name in &live.boards {
                list = list.child(
                    div()
                        .id(SharedString::from(format!("db-{}-{}", live.name, name)))
                        .flex()
                        .items_center()
                        .gap_1()
                        .pl(px(ms.gutter()))
                        .pr_2()
                        .py(px(2.0))
                        .cursor_pointer()
                        .hover(|d| d.bg(t.hover_mark()))
                        .tooltip(self.tip("tip.open_board", None))
                        .child(self.icon_inline("\u{f00a}", t.accent()))
                        .child(self.line_in(name.clone(), ms.small(), t.fg(), ms.line_w() - ms.base() - 14.0))
                        .on_click(cx.listener({
                            let (cn, n) = (live.name.clone(), name.clone());
                            move |this, _, _, cx| {
                                this.open_board(&cn, &n, cx);
                            }
                        }))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener({
                                let (cn, n) = (live.name.clone(), name.clone());
                                move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                    this.open_menu(
                                        crate::menu::Target::Saved {
                                            conn: cn.clone(),
                                            name: n.clone(),
                                            kind: crate::menu::SavedKind::Board,
                                        },
                                        ev.position,
                                        cx,
                                    );
                                }
                            }),
                        ),
                );
            }
            if !live.queries.is_empty() {
                list = list.child(self.section(self.lang.tr("panel.saved_queries")));
                for q in &live.queries {
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("sq-{}-{}", live.name, q.name)))
                            .flex()
                            .items_center()
                            .gap_1()
                            .pl(px(ms.gutter()))
                            .pr_2()
                            .py(px(2.0))
                            .cursor_pointer()
                            .hover(|d| d.bg(t.hover_mark()))
                            .child(self.icon_inline("\u{f15c}", t.accent()))
                            .child(self.line_in(q.name.clone(), ms.small(), t.fg(), ms.line_w() - ms.base() - 14.0))
                            // The same as the history: one click loads the
                            // saved query, two run it.
                            .on_click(cx.listener({
                                let (c, n, s) = (live.name.clone(), q.name.clone(), q.sql.clone());
                                move |this, ev: &gpui::ClickEvent, _, cx| {
                                    this.open_sql(&c, &n, &s, cx);
                                    if ev.click_count() >= 2 {
                                        if let Some(tb) = this.tabs.get(this.active) {
                                            let id = tb.id;
                                            this.run_tab(id, cx);
                                        }
                                    }
                                    cx.notify();
                                }
                            }))
                            // Removing a saved query was possible from nowhere
                            // at all: the engine has had the method since
                            // protocol 2 and no control ever called it.
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener({
                                    let (c, n) = (live.name.clone(), q.name.clone());
                                    move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                        this.open_menu(
                                            crate::menu::Target::Saved {
                                                conn: c.clone(),
                                                name: n.clone(),
                                                kind: crate::menu::SavedKind::Query,
                                            },
                                            ev.position,
                                            cx,
                                        );
                                    }
                                }),
                            ),
                    );
                }
                list = list.child(self.section(self.lang.tr("panel.schema")));
            }
            for node in live
                .nodes
                .iter()
                .filter(|n| crate::workspace::node_matches(n, &filter))
            {
                list = list.child(self.node_el(&live.name, node, 0, cx));
            }
        }
        panel.child(list)
    }

    /// One schema node. A branch toggles; a leaf OPENS and runs.
    fn node_el(&self, conn: &str, node: &Node, depth: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = self.t();
        let ms = self.scale;
        let key = format!("{conn}/{}/{}", node.kind, node.name);
        let is_branch = !node.children.is_empty();
        // A table or a collection is a LEAF of the schema and still has an
        // inside: its fields and its indexes. The engine has answered both all
        // along and the tree stopped here.
        let is_object = matches!(node.kind.as_str(), "table" | "view" | "collection");
        let open = self.open_nodes.contains(&key);
        let glyph = match node.kind.as_str() {
            "database" => "\u{f1c0}",
            "schema" => "\u{f07b}",
            "table" => "\u{f0ce}",
            "view" => "\u{f06e}",
            // Its own glyph. A collection drew the DATABASE icon, so in a Mongo
            // tree the database and everything in it were the same mark and the
            // only difference was the indent.
            "collection" => "\u{f0c5}",
            _ => "\u{f0ce}",
        };

        let (conn_s, name_s, schema_s, kind_s, key_s) = (
            conn.to_string(),
            node.name.clone(),
            node.schema.clone(),
            node.kind.clone(),
            key.clone(),
        );

        let row = div()
            .id(SharedString::from(key.clone()))
            .flex()
            .items_center()
            .gap_1()
            .pl(px(ms.gutter() + depth as f32 * ms.indent()))
            .pr_2()
            .py(px(2.0))
            .cursor_pointer()
            .hover(|d| d.bg(t.hover_mark()))
            .child({
                // A table has TWO things to do: open it, and look inside it.
                // The row keeps the common one; the arrow is its own target for
                // the other, so neither can be mistaken for the other.
                let mark = if is_branch || is_object {
                    if open { "\u{f0d7}" } else { "\u{f0da}" }
                } else {
                    " "
                };
                let plain = div()
                    .w(px(ms.base()))
                    .flex_none()
                    .text_size(ms.tiny())
                    .text_color(t.muted())
                    .child(SharedString::from(mark));
                if !is_object {
                    return_plain(plain)
                } else {
                    let (k, c, n, sc, kd) = (
                        key.clone(),
                        conn.to_string(),
                        node.name.clone(),
                        node.schema.clone(),
                        node.kind.clone(),
                    );
                    plain
                        .id(SharedString::from(format!("ar-{key}")))
                        .cursor_pointer()
                        .tooltip(crate::tip::Tip::build(
                            "Fields and indexes",
                            None,
                            self.theme.clone(),
                            self.scale,
                        ))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.toggle_inside(&k, &c, &n, sc.as_deref(), &kd);
                                cx.notify();
                            }),
                        )
                        .into_any_element()
                }
            })
            .child(self.icon_inline(glyph, t.accent()))
            // A node is indented by its depth, so the room it has shrinks as
            // the tree goes deeper — the width has to say so, or a deep leaf
            // would be cut without an ellipsis again.
            .child(self.line_tip(
                node.name.clone(),
                ms.body(),
                t.fg(),
                (ms.line_w() - 8.0 - depth as f32 * 12.0 - ms.base() * 2.2).max(ms.base() * 3.0),
                format!("nd-{conn}-{}-{}", node.kind, node.name),
            ))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    if is_branch {
                        if this.open_nodes.contains(&key_s) {
                            this.open_nodes.remove(&key_s);
                        } else {
                            this.open_nodes.insert(key_s.clone());
                        }
                        cx.notify();
                        return;
                    }
                    // The row OPENS the object. Looking inside it is the arrow
                    // at the left, which has its own handler — guessing from
                    // the pointer's x would be the window making assumptions
                    // about its own layout.
                    this.open_object(&conn_s, &name_s, schema_s.as_deref(), &kind_s, cx);
                    cx.notify();
                }),
            )
            // And the right button: open, look inside, put the name in the
            // statement, copy the name, copy the DDL. Four of those five had no
            // control anywhere in the window.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener({
                    let (c, n, sc, kd) = (
                        conn.to_string(),
                        node.name.clone(),
                        node.schema.clone(),
                        node.kind.clone(),
                    );
                    // Whether the DRIVER has DDL at all — the engine declares
                    // it, and offering a copy that answers nothing is worse
                    // than a dimmed line.
                    let has_ddl = self
                        .live(conn)
                        .and_then(|l| self.meta(&l.driver))
                        .map_or(false, |m| m.caps.ddl)
                        && is_object;
                    move |this, ev: &gpui::MouseDownEvent, _, cx| {
                        // WHERE a new table would go: inside this node when
                        // it is a schema, beside it when it is something in
                        // one. Only this side knows which, because only this
                        // side knows what was clicked.
                        let into = if kd == "schema" || kd == "database" {
                            Some(n.clone())
                        } else {
                            sc.clone()
                        };
                        let new_ops = this.ddl_ops_for(&c, lode_proto::DdlScope::New);
                        // What can be done TO this object — dropping it. Only on
                        // something that IS one: a schema is not dropped from here.
                        let object_ops = if is_object {
                            this.ddl_ops_for(&c, lode_proto::DdlScope::Object)
                        } else {
                            Vec::new()
                        };
                        this.open_menu(
                            crate::menu::Target::Node {
                                conn: c.clone(),
                                name: n.clone(),
                                schema: into,
                                kind: kd.clone(),
                                has_ddl,
                                new_ops,
                                object_ops,
                            },
                            ev.position,
                            cx,
                        );
                    }
                }),
            );

        let mut out = div().flex().flex_col().child(row);
        if is_branch && open {
            for child in &node.children {
                out = out.child(self.node_el(conn, child, depth + 1, cx));
            }
        }
        if is_object && open {
            out = out.child(self.node_inside(&key, conn, node, depth + 1, cx));
        }
        out.into_any_element()
    }

    /// What is INSIDE a table or a collection: its fields and its indexes.
    ///
    /// Both come straight from the engine — `schema.columns` and
    /// `schema.indexes` — and neither has ever been shown. The type beside each
    /// field is the same word the grid's headers and the Tree's badges use,
    /// because one dictionary serving three places is the whole point of having
    /// written it.
    fn node_inside(
        &self,
        key: &str,
        conn: &str,
        node: &Node,
        depth: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (t, ms) = (self.t(), self.scale);
        let pad = 16.0 + depth as f32 * 12.0;
        // A GUIDE down the level, so a long list of fields still says which
        // object it belongs to. A tree indented by whitespace alone is read by
        // counting pixels; a line is read by following it.
        // The rail stands one gutter in from where the rows would have been,
        // and the rows start one gutter after it — so the text lines up
        // exactly where it did before the rail existed, and the gap follows
        // the type scale like every other length here.
        let gap = ms.gutter();
        let mut out = div()
            .flex()
            .flex_col()
            .ml(px(pad - gap))
            .pl(px(gap))
            .border_l_1()
            .border_color(t.divider());
        // Everything inside is already shifted by the rail, so the rows below
        // are drawn from its edge rather than from the panel's.
        let pad = 0.0f32;

        let fields = self.node_fields.get(key);
        let indexes = self.node_indexes.get(key);
        if fields.is_none() && indexes.is_none() {
            return out
                .child(
                    div()
                        .pl(px(pad))
                        .py(px(1.0))
                        .child(self.small(self.tr("ui.reading"), t.muted())),
                )
                .into_any_element();
        }

        if let Some(cols) = fields {
            // WHERE the types came from, said on the heading. A type the server
            // declared and a type worked out from twenty documents are
            // different claims and must not look alike — the same rule as the
            // column headers' "67% of 3".
            let sample = self.node_sample.get(key);
            let basis = match sample {
                Some(rows) if !rows.is_empty() => {
                    format!("Fields ({}) \u{b7} types from a sample of {}", cols.len(), rows.len())
                }
                _ => format!("Fields ({})", cols.len()),
            };
            // A SECTION THAT FOLDS. Thirteen fields above two indexes means
            // the indexes are off the bottom of the panel, and a heading that
            // cannot be shut is a heading that costs whatever is under it.
            let fkey = format!("{key}/fields");
            let fopen = !self.shut_groups.contains(&fkey);
            out = out.child(
                div()
                    .id(SharedString::from(fkey.clone()))
                    .flex()
                    .items_center()
                    .gap_1()
                    .pl(px(pad))
                    .py(px(1.0))
                    .cursor_pointer()
                    .hover(|d| d.bg(t.hover_mark()))
                    .child(self.caret(fopen))
                    .child(self.small(basis, t.title()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.shut_groups.remove(&fkey) {
                            this.shut_groups.insert(fkey.clone());
                        }
                        this.remember();
                        cx.notify();
                    })),
            );
            for c in cols.iter().filter(|_| fopen) {
                // The declared type, when the driver declares one. A document
                // store does NOT — `schema.columns` comes back with an empty
                // type for every field of a collection — and there are no
                // values here to derive one from, so the honest answer is to
                // say nothing. Running it through the dictionary anyway would
                // print `null` beside all fourteen fields, which is not a gap
                // but a wrong answer.
                let declared = c.type_name.trim();
                let shown: Option<&'static str> = if !declared.is_empty() {
                    // The driver says. Relational drivers do.
                    Some(crate::workspace::type_badge(&Value::Null, Some(declared)))
                } else {
                    // It does not, so the documents are asked. `column_summary`
                    // is the same function the grid's headers use, so `mixed`
                    // means the same thing in both places and a field that is
                    // sometimes a string and sometimes a number says so.
                    self.node_sample
                        .get(key)
                        .zip(self.node_sample_cols.get(key))
                        .and_then(|(rows, names)| {
                            let i = names.iter().position(|n| n == &c.name)?;
                            let sum = crate::workspace::column_summary(rows, i, None);
                            (sum.present > 0).then_some(sum.kind)
                        })
                };
                let name = c.name.clone();
                out = out.child(
                    div()
                        .id(SharedString::from(format!("fld-{key}-{}", c.name)))
                        .flex()
                        .items_center()
                        .gap_2()
                        .pl(px(pad + 12.0))
                        .py(px(1.0))
                        .cursor_pointer()
                        .hover(|d| d.bg(t.hover_mark()))
                        // A click puts the NAME where text is being written.
                        // Details belong on the row, not behind a click, and
                        // the name is the thing somebody is about to type.
                        .tooltip(crate::tip::Tip::build(
                            match shown {
                                Some(ty) => format!(
                                    "{} · {ty}{}",
                                    c.name,
                                    if c.primary { " · key" } else { "" }
                                ),
                                None => format!(
                                    "{}{}",
                                    c.name,
                                    if c.primary { " · key" } else { "" }
                                ),
                            },
                            None,
                            self.theme.clone(),
                            self.scale,
                        ))
                        // WHAT IT IS, as a mark. The word is still there to
                        // the right; this is the one that can be scanned down
                        // a column of thirteen without reading any of them.
                        .child(self.icon_at(
                            crate::workspace::field_glyph(shown.unwrap_or("str"), c.primary),
                            if c.primary { t.accent() } else { t.muted() },
                            ms.small(),
                        ))
                        .child(self.line_flex(c.name.clone(), ms.small(), t.fg()))
                        .when_some(shown, |d, ty| {
                            d.child(
                                div()
                                    .flex_none()
                                    .text_size(ms.tiny())
                                    .text_color(t.badge(ty))
                                    .child(ty),
                            )
                        })
                        .when(c.primary, |d| {
                            d.child(
                                div()
                                    .flex_none()
                                    .text_size(ms.tiny())
                                    .text_color(t.accent())
                                    .child(self.tr("ui.key")),
                            )
                        })
                        // A REFERENCE, as a mark rather than as a name: the
                        // tree is a narrow column and `\u{2192} customers.id`
                        // beside every foreign key would push the names out of
                        // it. The arrow says there is one and the tooltip says
                        // where; the Schema tab spells it out and can be
                        // clicked.
                        .when_some(c.references.as_ref(), |d, r| {
                            d.child(
                                div()
                                    .id(SharedString::from(format!("fk-{key}-{}", c.name)))
                                    .flex_none()
                                    .text_size(ms.tiny())
                                    .text_color(t.accent())
                                    .tooltip(crate::tip::Tip::build(
                                        match &r.schema {
                                            Some(sc) => {
                                                format!("{} \u{2192} {sc}.{}.{}", c.name, r.table, r.column)
                                            }
                                            None => {
                                                format!("{} \u{2192} {}.{}", c.name, r.table, r.column)
                                            }
                                        },
                                        None,
                                        self.theme.clone(),
                                        self.scale,
                                    ))
                                    .child("\u{2192}"),
                            )
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.insert_into_editor(&name, cx);
                        }))
                        // RIGHT-CLICK offers the schema changes this dialect
                        // can write out. On the column, because that is what
                        // "add a column beside this one" is about.
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener({
                                let (cn, tbl, sch, fld) = (
                                    conn.to_string(),
                                    node.name.clone(),
                                    node.schema.clone(),
                                    c.name.clone(),
                                );
                                move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                    let ops = this.ddl_ops_for(&cn, lode_proto::DdlScope::Column);
                                    if ops.is_empty() {
                                        return;
                                    }
                                    this.open_menu(
                                        crate::menu::Target::Field {
                                            conn: cn.clone(),
                                            table: tbl.clone(),
                                            schema: sch.clone(),
                                            field: fld.clone(),
                                            index: false,
                                            ops,
                                        },
                                        ev.position,
                                        cx,
                                    );
                                }
                            }),
                        ),
                );
            }
        }

        if let Some(idx) = indexes {
            let ikey = format!("{key}/indexes");
            let iopen = !self.shut_groups.contains(&ikey);
            out = out.child(
                div()
                    .id(SharedString::from(ikey.clone()))
                    .flex()
                    .items_center()
                    .gap_1()
                    .pl(px(pad))
                    .py(px(1.0))
                    .cursor_pointer()
                    .hover(|d| d.bg(t.hover_mark()))
                    .child(self.caret(iopen))
                    .child(self.small(format!("Indexes ({})", idx.len()), t.title()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.shut_groups.remove(&ikey) {
                            this.shut_groups.insert(ikey.clone());
                        }
                        this.remember();
                        cx.notify();
                    })),
            );
            for i in idx.iter().filter(|_| iopen) {
                out = out.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .pl(px(pad + 12.0))
                        .py(px(1.0))
                        // The same as a field's name: it gives way, and the
                        // word beside it does not — `unique` was the thing
                        // being cut off.
                        .child(
                            div()
                                .id(SharedString::from(format!("idx-{key}-{}", i.name)))
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .truncate()
                                .text_size(ms.small())
                                .text_color(t.muted())
                                .tooltip(crate::tip::Tip::build(
                                    format!("{} ({})", i.name, i.columns.join(", ")),
                                    None,
                                    self.theme.clone(),
                                    self.scale,
                                ))
                                .child(SharedString::from(format!(
                                    "{} ({})",
                                    i.name,
                                    i.columns.join(", ")
                                ))),
                        )
                        .when(i.unique, |d| {
                            d.child(
                                div()
                                    .flex_none()
                                    .text_size(ms.tiny())
                                    .text_color(t.accent())
                                    .child(self.tr("ui.unique")),
                            )
                        }),
                );
            }
        }
        out.into_any_element()
    }

    fn tabs_el(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.t();
        let ms = self.scale;
        // THE TABS GIVE WAY, AND THEN THE STRIP SCROLLS.
        //
        // Twelve tabs pushed the twelfth off the right edge with no sign that
        // it was there, and nothing could reach it but the palette. Scrolling
        // alone was not the answer: a tab somebody has just opened is off the
        // edge the moment it opens, and a strip nobody knows to scroll is a
        // strip with the new tab missing from it.
        //
        // So two things, both of them the layout's arithmetic and not mine:
        // each tab SHRINKS (down to `floor` below, where the title has given
        // all it has), and past that the strip scrolls — and it is scrolled to
        // the chosen tab whenever the choice changes, which is the case that
        // looked like a missing tab.
        if self.tab_shown.get() != Some(self.active) {
            self.tab_shown.set(Some(self.active));
            self.tab_scroll.scroll_to_item(self.active);
        }
        // Icon, mark, a few letters of the title and the cross. Narrower than
        // this is a tab nobody can read or close, so this is where shrinking
        // stops and scrolling starts.
        let floor = ms.base() * 5.0;
        let mut strip = div()
            .id("tab-strip")
            .track_scroll(&self.tab_scroll)
            .flex()
            .items_center()
            .flex_1()
            // The other half of `flex_1`, and the reason the strip can be
            // narrower than the tabs in it at all.
            .min_w_0()
            .h_full()
            .overflow_x_scroll()
            // EVERY delta moves it: a sideways one from a trackpad, and a
            // plain vertical wheel too, because the pointer is over a strip
            // where up and down mean nothing.
            .on_scroll_wheel(cx.listener(move |this, ev: &gpui::ScrollWheelEvent, _, cx| {
                let d = ev.delta.pixel_delta(px(ms.tab_h()));
                let (dx, dy) = (f32::from(d.x), f32::from(d.y));
                if dx.abs() > 0.0 {
                    this.scroll_tabs(-dx);
                    cx.notify();
                } else if dy.abs() > 0.0 {
                    this.scroll_tabs(dy);
                    cx.notify();
                }
            }));

        for (i, tab) in self.tabs.iter().enumerate() {
            let on = i == self.active;
            let id = tab.id;
            // What this tab's statement is doing, in one glyph. A tab said
            // nothing about its own state, so a query running in the third tab
            // looked exactly like the four that were idle.
            // THE OBJECT'S NAME, when the tab is a browse of one. The title is
            // the first forty characters of the statement, which for a browse
            // is `SELECT * FROM "shop"."orders" LIMIT 200` — forty characters
            // of punctuation to say "orders". The statement is still on hover,
            // where a long name belongs.
            let label = match &tab.object {
                Some((name, _)) => name.clone(),
                None => tab.title.clone(),
            };
            let mark = crate::workspace::tab_mark(tab.state);
            let mark_colour = match tab.state {
                RunState::Failed => t.error(),
                RunState::Cancelled => t.warning(),
                _ => t.accent(),
            };
            strip = strip.child(
                div()
                    .id(SharedString::from(format!("tab-{}", tab.id)))
                    .group(SharedString::from(format!("tab-g-{}", tab.id)))
                    .flex()
                    .items_center()
                    // TIGHT. Twelve pixels of padding on each side and eight
                    // between the icon and the name is a third of a narrow
                    // tab spent on air, and the air is what the name needed.
                    .gap_1()
                    .px_1()
                    .h_full()
                    // Gives way as the strip fills, but never below `floor`.
                    // An EXPLICIT minimum is what lets it shrink at all: a
                    // flex item's automatic minimum is its content, which is
                    // the whole title.
                    .flex_shrink()
                    .min_w(px(floor))
                    .overflow_hidden()
                    .cursor_pointer()
                    // No line between tabs: each one already has its own edge
                    // — the chosen one a fill and an accent underline, the
                    // rest the strip's background — and a separator as well
                    // was a second rule saying the same thing, in a palette
                    // where it read as a grid.
                    // The chosen tab is marked by an EDGE as well as a fill: on
                    // several palettes `base` and `panel` are a hair apart, and
                    // the fill alone left the strip looking like one block.
                    .when(on, |d| d.bg(t.base()).border_b_2().border_color(t.accent()))
                    .when(!on, |d| d.border_b_2().border_color(t.panel()))
                    .hover(|d| d.bg(t.hover_mark()))
                    .child(
                        // The tab carries its connection's driver, because tabs
                        // from different connections sit side by side — and in
                        // the same square as every other inline icon, so a row
                        // of tabs does not look like a row of two sizes.
                        self.icon_inline(DB_GLYPH, t.accent()),
                    )
                    .children(mark.map(|g| self.icon_inline(g, mark_colour)))
                    .child(
                        // THE TITLE IS WHAT GIVES WAY, with the whole of it on
                        // hover.
                        //
                        // It used to be given a FIXED width — a tab titled by
                        // the first forty characters of a query made the strip
                        // as wide as the query — and a fixed width cannot
                        // shrink, so twenty tabs still did not fit.
                        //
                        // `flex_1` is not the answer either, and was tried: it
                        // sets the basis to ZERO, so the title counts for
                        // nothing in the tab's natural width and every tab
                        // came out at its floor with the title cut, two tabs
                        // or twenty. What is wanted is the opposite — the
                        // title's OWN width, up to a ceiling, and shrinking
                        // from there when the strip fills.
                        //
                        // The tooltip is unconditional now, because how much
                        // was cut is the layout's answer and is not known here.
                        div()
                            .id(SharedString::from(format!("tabt-{}", tab.id)))
                            .flex_shrink()
                            .min_w_0()
                            .max_w(px(ms.base() * 14.0))
                            .truncate()
                            .text_size(ms.body())
                            .text_color(if on { t.fg() } else { t.muted() })
                            .tooltip(crate::tip::Tip::build(
                                tab.title.to_string(),
                                None,
                                self.theme.clone(),
                                ms,
                            ))
                            .child(SharedString::from(label)),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("tabx-{}", tab.id)))
                            // The cross keeps its size while the title gives
                            // way: a tab that cannot be closed is worse than a
                            // tab that cannot be read.
                            .flex_none()
                            // Shown on the chosen tab and under the pointer. On
                            // every tab at once it is a row of crosses, and the
                            // one people press by accident is a neighbour's.
                            .when(!on, |d| {
                                d.invisible().group_hover(
                                    SharedString::from(format!("tab-g-{}", tab.id)),
                                    |d| d.visible(),
                                )
                            })
                            .tooltip(self.tip("tip.close_tab", None))
                            .hover(|d| d.bg(t.hover_mark()))
                            .child(self.action_tight("\u{f00d}", t.muted()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.close_tab(id);
                                cx.notify();
                            })),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            if let Some(p) = this.tabs.iter().position(|t| t.id == id) {
                                this.active = p;
                                crate::workspace::mru_touch(&mut this.mru, id);
                            }
                            cx.notify();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener({
                            let others = self.tabs.len() > 1;
                            move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                this.open_menu(
                                    crate::menu::Target::Tab { tab: id, others },
                                    ev.position,
                                    cx,
                                );
                            }
                        }),
                    ),
            );
        }
        // THE ARROWS, when there is anything past the edge.
        //
        // A strip that scrolls with no sign that it scrolls is a strip whose
        // extra tabs are still invisible — the same complaint the grid had,
        // and the same answer. `max_offset` is filled during PAINT, so the
        // first frame shows none and every frame after shows the truth.
        //
        // They are OUTSIDE the strip on purpose: a child of the strip would
        // scroll away with the tabs, and would shift every index by one —
        // which is what `scroll_to_item` counts in.
        let over = f32::from(self.tab_scroll.max_offset().width);
        self.tab_overflow.set(over);
        let step = ms.base() * 14.0;
        let arrow = |id: &'static str, glyph: &'static str| {
            div()
                .id(SharedString::from(id))
                .flex_none()
                .cursor_pointer()
                .hover(|d| d.bg(t.hover_mark()))
                .child(self.action_el(glyph, t.muted()))
        };
        div()
            .flex()
            .items_center()
            .w_full()
            .h(px(ms.tab_h()))
            .flex_none()
            .bg(t.panel())
            .border_b_1()
            .border_color(t.border())
            .children((over > 0.5).then(|| {
                arrow("tabs-left", "\u{f0d9}").on_click(cx.listener(move |this, _, _, cx| {
                    this.scroll_tabs(step);
                    cx.notify();
                }))
            }))
            .child(strip)
            .children((over > 0.5).then(|| {
                arrow("tabs-right", "\u{f0da}").on_click(cx.listener(move |this, _, _, cx| {
                    this.scroll_tabs(-step);
                    cx.notify();
                }))
            }))
    }

    /// THE WRITE THE ENGINE HAS DESCRIBED BUT NOT DONE, as a card.
    ///
    /// It used to be drawn inside the row's DETAIL PANEL, which is open only
    /// when somebody has opened a row in the grid. Saving from the tree or
    /// from the JSON therefore did nothing anybody could see: the engine
    /// answered with the statement and the question about it was drawn in a
    /// panel that was not on screen, so the change simply never happened.
    ///
    /// Where a write was started from has nothing to do with where the
    /// question about it belongs, which is in front of the person who asked.
    fn write_card(&self, tab: &Tab, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let (t, ms) = (self.t(), self.scale);
        let p = tab.pending_write.as_ref()?;
        let tab_id = tab.id;
        let was_new = p.insert;
let mut ask = div()
                .flex()
                .flex_col()
                .gap_1()
                .px_3()
                .py_1()
                .bg(t.panel())
                .border_t_1()
                .border_color(t.error())
                .child(self.small(
                    p.reason.clone().unwrap_or_else(|| {
                        "this changes stored data".to_string()
                    }),
                    t.error(),
                ))
                // The statement is the ENGINE's, shown verbatim. A client that
                // displayed its own version and sent another would be asking
                // about one thing and doing a different one.
                .child(
                    div()
                        .text_size(ms.small())
                        .text_color(t.fg())
                        .child(SharedString::from(p.statement.clone())),
                );
            ask = ask.child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        btn(
                            t,
                            ms,
                            "write-yes",
                            // The two words of the answer, in the language
                            // the window is in: they were written out in
                            // English here, and an `if` is not a literal so
                            // the catalogue guardrail never saw them.
                            if p.delete {
                                self.tr("write.delete_it")
                            } else if p.insert {
                                self.tr("write.insert_it")
                            } else {
                                self.tr("ui.save")
                            },
                            Btn::Danger,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                                this.apply_write(tab_id, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        btn(t, ms, "write-no", self.tr("ui.cancel"), Btn::Quiet)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(tb) = this.tabs.iter_mut().find(|x| x.id == tab_id) {
                                    tb.pending_write = None;
                                    // Back to the form, with everything still
                                    // in it. "Not that statement" is almost
                                    // never "not that row", and retyping ten
                                    // boxes to change one of them is the
                                    // behaviour of a program nobody trusts
                                    // with the eleventh.
                                    tb.inserting = was_new;
                                }
                                cx.notify();
                            })),
                    ),
            );
        Some(ask.w_full().flex_none().into_any_element())
    }

    /// THE ROW THAT ASKS WHAT TO CALL SOMETHING.
    ///
    /// Above the view, only while a save is waiting for a name. Not a modal
    /// over the result: the thing being named is the result, and covering it
    /// up to ask what to call it is exactly backwards.
    ///
    /// It used to be drawn inside the RESULT view alone, and a SCRIPT tab
    /// draws its own body — so pressing Save on a script set `naming`, the
    /// row never appeared anywhere, the name never arrived, and the save
    /// waiting for it waited forever. A script could not be saved at all.
    /// Anything that can be named draws this.
    fn naming_el(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let (t, ms) = (self.t(), self.scale);
        let what = self.naming.clone()?;
        Some(

                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .w_full()
                    .px_3()
                    .py_1()
                    .flex_none()
                    .bg(t.raised())
                    .border_b_1()
                    .border_color(t.accent())
                    .child(self.small(
                        match &what {
                            NameFor::Folder(conn) => {
                                format!("{} {conn}", self.lang.tr("name.folder"))
                            }
                            other => {
                                format!("{} {}", self.lang.tr("result.name_it"), other.what())
                            }
                        },
                        t.muted(),
                    ))
                    .child(div().flex_1().text_size(ms.body()).child(self.save_name.clone()))
                    .child(
                        btn(t, ms, "name-ok", self.tr("ui.save"), Btn::Link)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let name = this.save_name.read(cx).text().trim().to_string();
                                this.named(name, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        btn(t, ms, "name-no", self.tr("ui.cancel"), Btn::Quiet)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.naming = None;
                                cx.notify();
                            })),
                    )
            .into_any_element(),
        )
    }

    fn result_el(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = self.t();
        let ms = self.scale;
        let Some(tab) = self.tabs.get(self.active) else {
            return div()
                .flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(self.empty_state("result.empty_title", "result.empty_hint"))
                .into_any_element();
        };

        // THE OTHER KINDS OF TAB, each with the naming row above it.
        //
        // Each of these draws its own body and returns, which is why the row
        // goes on here rather than inside any one of them: a script, a
        // dashboard and a diagram can all be saved under a name, and the one
        // that could not was the one whose view had no row.
        let other = if tab.board.is_some() {
            // A dashboard tab is not a result tab: no statement box, no grid,
            // no row. It draws saved charts on a grid of twelve columns.
            Some(self.board_el(tab, cx))
        } else if tab.script.is_some() {
            // Nor is a SCRIPT tab: a body in a language, and what it printed.
            Some(self.script_el(tab, cx))
        } else if tab.diagram.is_some() {
            // Nor is a DIAGRAM: boxes and the lines between them.
            Some(self.diagram_el(tab, cx))
        } else {
            None
        };
        if let Some(view) = other {
            return div()
                .flex()
                .flex_col()
                .size_full()
                .children(self.naming_el(cx))
                .child(div().flex_1().min_h_0().child(view))
                .into_any_element();
        }

        let mut body = div().flex().flex_col().size_full();

        // ── breadcrumbs and numbers ─────────────────────────────────────────
        let rows_word = self.lang.tr("result.rows");
        let count = match (tab.total, tab.rows.len()) {
            (Some(total), _) => format!("{total} {rows_word}"),
            (None, n) => format!("{n} {rows_word} loaded"),
        };
        let mut sub_row = div().flex().items_center().gap_3();
        let tab_id = tab.id;
        for s in SubTab::all() {
            let on = tab.sub == s;
            let usable = s.implemented();
            // **They take a click now.** These were bare `div`s with no id and
            // no handler, so `tab.sub` could only be set by restoring a session
            // — four words that look like a row of tabs and did nothing at all.
            // The ones that are not built stay unclickable rather than
            // switching to an empty view.
            sub_row = sub_row.child(
                div()
                    .id(SharedString::from(format!("sub-{}-{}", tab_id, s.label())))
                    .when(usable && !on, |d| d.cursor_pointer().hover(|d| d.text_color(t.fg())))
                    .text_size(ms.small())
                    .text_color(if on {
                        t.fg()
                    } else if usable {
                        t.muted()
                    } else {
                        // Laid out but not built; shown so the row does not
                        // rearrange when they arrive.
                        t.disabled()
                    })
                    // The catalogue's word, not the stored one: `label` is
                    // what goes in the session file and must not move.
                    .child(self.tr(s.key()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !usable {
                            return;
                        }
                        if let Some(t) = this.tabs.iter_mut().find(|t| t.id == tab_id) {
                            t.sub = s;
                        }
                        this.remember();
                        cx.notify();
                    })),
            );
        }

        body = body.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .w_full()
                .px_3()
                .py_1()
                .bg(t.panel())
                .border_b_1()
                .border_color(t.border())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .children(self.live(&tab.conn_name).map(|l| {
                            let link = crate::workspace::link_label(l.encrypted, l.tunneled);
                            div()
                                .id("crumb-lock")
                                .text_size(ms.tiny())
                                .text_color(if link.safe { t.muted() } else { t.error() })
                                .tooltip(self.tip(link.tip, None))
                                .child(SharedString::from(link.glyph))
                        }))
                        .child(self.small(tab.conn_name.clone(), t.muted()))
                        .child(self.small("›", t.divider()))
                        .child(self.small(tab.title.clone(), t.fg()))
                        .child(self.small(count, t.muted()))
                        .child(self.small(format!("{} ms", tab.ms), t.muted())),
                ),
        );

        // ── the naming row ──────────────────────────────────────────────────
        body = body.children(self.naming_el(cx));

        // ── view switch ─────────────────────────────────────────────────────
        // The sub-tabs belong HERE, next to the views, not pinned to the far
        // corner of the breadcrumbs: they are about the result below them.
        let mut views = div().flex().items_center().gap_2().px_3().py_1();
        views = views.child(sub_row).child(self.small("│", t.divider()));
        for v in [ResultView::Tree, ResultView::Table, ResultView::Json, ResultView::Chart] {
            let on = tab.view == v;
            let tab_id = tab.id;
            views = views.child(
                chip(t, ms, format!("view-{}-{}", tab_id, v.label()), self.tr(v.key()), on)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(tb) = this.tabs.iter_mut().find(|t| t.id == tab_id) {
                            tb.view = v;
                        }
                        cx.notify();
                    })),
            );
        }
        let running = tab.state == RunState::Running;
        // Off, not merely grey: a disabled control that still takes the click
        // looks like one that worked. See `widgets::btn_off`.
        if !running {
            views = views.child(crate::widgets::btn_off(t, ms, self.tr("result.cancel"), Btn::Quiet));
        }
        if running {
            views = views.child(
                btn(t, ms, "cancel", self.tr("result.cancel"), Btn::Danger)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cancel_active();
                        cx.notify();
                    })),
            );
        }
        if tab.view == ResultView::Chart {
            views = views.child(
                btn(t, ms, "save-chart", self.tr("result.save_chart"), Btn::Link)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.save_chart(cx);
                        cx.notify();
                    })),
            );
        }
        // ADDING A ROW, where the engine says a row can be written and this
        // tab is a table rather than a statement. Not drawn at all where it
        // cannot work: a tab showing a join has nothing to add a row TO, and
        // an off button there would be a question with no answer.
        if tab.object.is_some()
            && !tab.meta_columns.is_empty()
            && self.meta(&tab.driver).map_or(false, |m| m.caps.edit)
        {
            let tab_id = tab.id;
            views = views.child(
                btn(t, ms, "new-row", self.tr("result.new_row"), Btn::Link).on_click(
                    cx.listener(move |this, _, _, cx| {
                        this.begin_insert(tab_id, cx);
                    }),
                ),
            );
        }
        views = views.child(
            btn(t, ms, "save-query", self.tr("result.save_query"), Btn::Link)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.save_query(cx);
                    cx.notify();
                })),
        );
        let has_rows = !tab.rows.is_empty();
        // A control nobody can use still has to be READABLE — greyed out to the
        // border colour it simply vanished, and a button that is invisible is
        // not disabled, it is missing.
        if !has_rows {
            views = views.child(crate::widgets::btn_off(t, ms, self.tr("result.export"), Btn::Quiet));
        }
        if has_rows {
            views = views.child(
                btn(t, ms, "export-toggle", self.tr("result.export"), Btn::Link)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.export_open = !this.export_open;
                        cx.notify();
                    })),
            );
        }
        body = body.child(views);
        body = body.child(self.query_bar(tab, cx));
        if self.export_open {
            body = body.child(self.export_row(tab, cx));
        }

        // SEVERAL statements in the box, waiting for a person to say so.
        //
        // Before the first one runs, not after: "run five statements?" asked
        // once is a decision, and five results appearing one after another
        // without being asked is a surprise.
        if let Some(m) = self.multi.as_ref().filter(|m| m.tab == tab.id && !m.asked) {
            let n = m.stmts.len();
            let preview: Vec<String> = m
                .stmts
                .iter()
                .take(6)
                .enumerate()
                .map(|(i, s)| format!("{}. {}", i + 1, crate::workspace::draft_title(s)))
                .collect();
            let more = n.saturating_sub(preview.len());
            let mut card = div()
                .flex()
                .flex_col()
                .gap_1()
                .m_3()
                .p_2()
                .border_1()
                .border_color(t.warning())
                .child(self.small(format!("{n} statements in this editor"), t.warning()));
            for line in preview {
                card = card.child(self.small(line, t.fg()));
            }
            if more > 0 {
                card = card.child(self.small(format!("\u{2026} and {more} more"), t.muted()));
            }
            card = card
                .child(self.small(
                    self.tr("multi.order"),
                    t.muted(),
                ))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            btn(t, ms, "multi-run", format!("run all {n}"), Btn::Danger).on_click(
                                cx.listener(|this, _, _, cx| {
                                    if let Some(m) = this.multi.as_mut() {
                                        m.asked = true;
                                    }
                                    this.multi_step(cx);
                                }),
                            ),
                        )
                        .child(
                            // The FIRST one only, which is what somebody who
                            // pasted a file and wanted to try the top of it
                            // means.
                            btn(t, ms, "multi-first", self.tr("ui.just_first"), Btn::Secondary).on_click(
                                cx.listener(|this, _, _, cx| {
                                    let first =
                                        this.multi.as_ref().and_then(|m| m.stmts.first().cloned());
                                    let tab = this.multi.as_ref().map(|m| m.tab);
                                    this.multi = None;
                                    if let (Some(t), Some(s)) = (tab, first) {
                                        this.run_one(t, s);
                                    }
                                    cx.notify();
                                }),
                            ),
                        )
                        .child(
                            btn(t, ms, "multi-leave", self.tr("ui.cancel"), Btn::Quiet)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.multi = None;
                                    cx.notify();
                                })),
                        ),
                );
            body = body.child(card);
            return body.into_any_element();
        }

        // A statement the engine called destructive: the reason, the statement,
        // and two buttons. The same card the console shows, in the tab that
        // asked — nothing has been sent to the database at this point.
        if let Some((statement, reason)) = tab.confirm.clone() {
            let id = tab.id;
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .m_3()
                    .p_2()
                    .border_1()
                    .border_color(t.error())
                    .child(self.small(reason, t.error()))
                    .child(self.small(statement, t.fg()))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                btn(t, ms, "tab-confirm-run", self.tr("write.run_it"), Btn::Danger)
                                    .on_click(cx.listener(move |this, _, _, _cx| {
                                        // The statement the card is ABOUT, which
                                        // is the one that was classified — not
                                        // whatever the editor holds now.
                                        let mut asked = None;
                                        if let Some(tab) =
                                            this.tabs.iter_mut().find(|t| t.id == id)
                                        {
                                            asked = tab.confirm.take().map(|(s, _)| s);
                                        }
                                        // Confirmed by a person, and the engine
                                        // is told so — it refuses when it was not.
                                        if let Some(s) = asked {
                                            this.run_tab_confirmed(id, &s, true);
                                        }
                                    })),
                            )
                            .child(
                                btn(t, ms, "tab-confirm-leave", self.tr("ui.cancel"), Btn::Quiet)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(tab) =
                                            this.tabs.iter_mut().find(|t| t.id == id)
                                        {
                                            tab.confirm = None;
                                        }
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
            return body.into_any_element();
        }

        if let Some(err) = &tab.error {
            body = body.child(
                div()
                    .m_3()
                    .p_2()
                    .border_1()
                    .border_color(t.error())
                    .text_size(ms.body())
                    .text_color(t.error())
                    .child(SharedString::from(err.clone())),
            );
            return body.into_any_element();
        }
        if running {
            // No percentage: no driver reports one, and a bar that moved would
            // be inventing progress.
            body = body.child(div().p_3().child(self.small(self.tr("ui.running"), t.muted())));
            return body.into_any_element();
        }

        // The Schema sub-tab describes the OBJECT, so the view switch and the
        // paging do not apply to it: it is not a different rendering of the
        // rows, it is a different subject.
        if tab.sub == SubTab::Schema {
            return body.child(self.schema_el(tab, cx)).into_any_element();
        }
        if tab.sub == SubTab::Builder {
            return body.child(self.builder_el(tab, cx)).into_any_element();
        }
        let view = match tab.view {
            ResultView::Table => self.table_el(tab, cx),
            ResultView::Tree => self.tree_el(tab, cx),
            ResultView::Json => self.json_el(tab, cx),
            ResultView::Chart => self.chart_el(tab, cx),
        };
        // The detail panel sits BESIDE the grid, not over it: the row it is
        // showing stays visible in its place among the others, which is half of
        // what you are looking at when you open one.
        // THE VIEW TAKES THE SLACK, AND IS ALLOWED TO BE SHORTER THAN ITS
        // CONTENT.
        //
        // It used to be added RAW — `None => view` — and every view sizes
        // itself `size_full`, which is 100% of this column. With the rows of
        // controls above it and the editing cards below it, 100% is more than
        // what is left, so the view hung off the bottom of the window and the
        // scroller inside it scrolled a box that was already too tall: the
        // last rows were under the edge of the screen and nothing could reach
        // them.
        //
        // `flex_1` gives it what is left over, and `min_h_0` is the half that
        // makes `flex_1` mean anything — a flex item's automatic minimum is
        // its CONTENT, so without it the item refuses to be shorter than the
        // hundred rows in it, the column overflows, and gpui's own scroll_max
        // stays zero. The exact twin of the grid's sideways scrolling, one
        // axis over.
        body = body.child(match self.detail_el(tab, cx) {
            Some(detail) => div()
                .flex()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .child(div().flex_1().min_w_0().overflow_hidden().child(view))
                .child(detail)
                .into_any_element(),
            None => div().flex_1().min_h_0().overflow_hidden().child(view).into_any_element(),
        });
        // THE EDITING CARDS GO UNDER WHICHEVER VIEW IS SHOWING.
        //
        // They were attached inside the grid, so editing started from the
        // tree or from the JSON set everything up correctly and then drew
        // the card in a view nobody was looking at — the record opened and
        // closed and nothing else appeared to happen. Where the editing can
        // be started from is not the view's business, so neither is where
        // the card is drawn.
        body = body.children(self.write_card(tab, cx));
        body = body.children(self.cell_card(tab, cx));
        body = body.children(self.doc_card(tab, cx));
        body = body.children(self.insert_card(tab, cx));
        body.into_any_element()
    }

    /// The result as bars.
    ///
    /// Drawn from the ROWS, not from the declared column types: a driver that
    /// declares nothing — sqlite usually does — would otherwise never be
    /// chartable, and a column declared INTEGER can still arrive holding text.
    // ── the dashboard canvas ─────────────────────────────────────────────────

    /// A board: a toolbar, a time range, and tiles on a grid of twelve columns.
    ///
    /// Tiles are placed ABSOLUTELY, with the left edge and the width as a
    /// fraction of twelve. That is the whole reason the grid is twelve: a
    /// fraction of twelve is exact for halves, thirds, quarters and sixths, so
    /// two tiles side by side meet on a pixel rather than nearly. The gutter is
    /// the tile's own padding, not a gap in the layout, which keeps the
    /// arithmetic to one division.
    /// The schema as a picture.
    ///
    /// The BOXES are elements and only the LINES are painted. A table's name
    /// and columns are text, and text wants the text system, a tooltip and a
    /// click — none of which a painted rectangle has.
    fn diagram_el(&self, tab: &Tab, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = self.t();
        let ms = self.scale;
        let Some(d) = tab.diagram.as_ref() else {
            return div().into_any_element();
        };
        let tab_id = tab.id;
        let conn = tab.conn_name.clone();

        // ── the head: how far it has got, and the zoom ──────────────────
        let mut head = div().flex().items_center().gap_2().px_2().py_1();
        head = head.child(self.small(
            if d.waiting > 0 {
                format!("{} of {} tables\u{2026}", d.tables.len(), d.tables.len() + d.waiting)
            } else if d.total > d.tables.len() {
                // SAID, not hidden: a diagram that quietly shows forty of four
                // hundred tables is a diagram that lies about the schema.
                format!(
                    "{} tables \u{2014} the first {} of {}",
                    d.tables.len(),
                    crate::workspace::DIAGRAM_MAX,
                    d.total
                )
            } else {
                format!("{} tables", d.tables.len())
            },
            if d.total > d.tables.len() && d.waiting == 0 { t.warning() } else { t.muted() },
        ));
        head = head.child(div().flex_1());
        for z in crate::diagram::ZOOMS {
            let on = (d.zoom - *z).abs() < 0.01;
            head = head.child(
                chip(t, ms, format!("dz-{tab_id}-{z}"), format!("{}%", (z * 100.0) as i32), on)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(dd) = this
                            .tabs
                            .iter_mut()
                            .find(|x| x.id == tab_id)
                            .and_then(|x| x.diagram.as_mut())
                        {
                            dd.zoom = *z;
                        }
                        cx.notify();
                    })),
            );
        }
        head = head.child(
            btn(t, ms, format!("d-copy-{tab_id}"), self.tr("ui.copy_refs"), Btn::Link).on_click(
                cx.listener(move |this, _, _, cx| this.copy_references(tab_id, cx)),
            ),
        );
        head = head.child(
            btn(t, ms, format!("d-tidy-{tab_id}"), self.tr("ui.lay_out"), Btn::Secondary).on_click(
                cx.listener(move |this, _, _, cx| {
                    if let Some(dd) = this
                        .tabs
                        .iter_mut()
                        .find(|x| x.id == tab_id)
                        .and_then(|x| x.diagram.as_mut())
                    {
                        // Back to the computed places: a picture dragged into
                        // a mess needs a way back that is not closing the tab.
                        for tb in dd.tables.iter_mut() {
                            tb.at = (0.0, 0.0);
                        }
                    }
                    cx.notify();
                }),
            ),
        );

        if d.tables.is_empty() {
            return div()
                .flex()
                .flex_col()
                .size_full()
                .child(head)
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(self.small(self.tr("ui.reading_schema"), t.muted())),
                )
                .into_any_element();
        }

        // ── where everything goes ───────────────────────────────────────
        let edges = crate::diagram::edges(&d.tables);
        let layers = crate::diagram::layers(&d.tables, &edges);
        let line_h = f32::from(ms.line_h());
        let head_h = ms.base() * 2.2;
        // How many columns a box shows. A table with forty columns would be a
        // box taller than the window and a picture of one table; the KEYS and
        // the REFERENCES are what a diagram is read for, so those come first
        // and the rest are counted.
        fn shown_of(tb: &crate::diagram::Table) -> Vec<&crate::diagram::Col> {
            let out: Vec<&crate::diagram::Col> = tb
                .columns
                .iter()
                .filter(|c| c.primary || c.points_at.is_some())
                .collect();
            if out.is_empty() {
                // A table with no key and no reference: its first few
                // columns, so the box says something rather than only its
                // name.
                return tb.columns.iter().take(6).collect();
            }
            out
        }
        let heights: std::collections::BTreeMap<String, f32> = d
            .tables
            .iter()
            .map(|tb| {
                (tb.name.clone(), crate::diagram::box_h(shown_of(tb).len(), line_h, head_h))
            })
            .collect();
        let computed = crate::diagram::place(&d.tables, &layers, |tb| {
            heights.get(&tb.name).copied().unwrap_or(head_h)
        });
        // A box that has been DRAGGED keeps where it was put; everything else
        // sits where the layout says.
        let places: std::collections::BTreeMap<String, (f32, f32)> = d
            .tables
            .iter()
            .map(|tb| {
                let at = if tb.at == (0.0, 0.0) {
                    computed.get(&tb.name).copied().unwrap_or((0.0, 0.0))
                } else {
                    tb.at
                };
                (tb.name.clone(), at)
            })
            .collect();
        let (w, h) = crate::diagram::extent(&places, &heights);
        let z = d.zoom;

        // ── the lines ───────────────────────────────────────────────────
        let linec = t.divider();
        let lines: Vec<((f32, f32), (f32, f32))> = edges
            .iter()
            .filter_map(|e| {
                let from = places.get(&e.from)?;
                let to = places.get(&e.to)?;
                // A SELF-reference has no line: it would be a stub from a box
                // to itself, which says less than the arrow already in the
                // row does.
                if e.from == e.to {
                    return None;
                }
                Some(crate::diagram::line_ends(
                    *from,
                    heights.get(&e.from).copied().unwrap_or(0.0),
                    *to,
                    heights.get(&e.to).copied().unwrap_or(0.0),
                ))
            })
            .collect();
        let canvas = gpui::canvas(
            move |_b, _w, _cx| {},
            move |bounds, _p, window, _cx| {
                let (x0, y0) = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
                for (a, b) in &lines {
                    let mut pb = gpui::PathBuilder::stroke(px(1.0));
                    pb.move_to(gpui::point(px(x0 + a.0 * z), px(y0 + a.1 * z)));
                    // A BEND rather than a straight line between the two
                    // middles: a straight line crosses whatever boxes are
                    // between them, and a line that leaves sideways and
                    // arrives sideways reads as a connection rather than as a
                    // scratch across the picture.
                    let mid = (a.0 + b.0) / 2.0;
                    pb.line_to(gpui::point(px(x0 + mid * z), px(y0 + a.1 * z)));
                    pb.line_to(gpui::point(px(x0 + mid * z), px(y0 + b.1 * z)));
                    pb.line_to(gpui::point(px(x0 + b.0 * z), px(y0 + b.1 * z)));
                    if let Ok(path) = pb.build() {
                        window.paint_path(path, linec);
                    }
                }
            },
        );

        // ── the boxes ───────────────────────────────────────────────────
        let mut canvas_el = div()
            .relative()
            .w(px(w * z + crate::diagram::BOX_W))
            .h(px(h * z + crate::diagram::GAP_Y))
            .child(canvas.absolute().size_full());
        for tb in &d.tables {
            let (x, y) = places.get(&tb.name).copied().unwrap_or((0.0, 0.0));
            let cols = shown_of(tb);
            let hidden = tb.columns.len() - cols.len();
            let mut card = div()
                .flex()
                .flex_col()
                .w(px(crate::diagram::BOX_W * z))
                .bg(t.panel())
                .border_1()
                .border_color(t.border())
                .child(
                    div()
                        .px_1()
                        .bg(t.header_bg())
                        .text_size(ms.small() * z)
                        .text_color(t.header_fg())
                        .child(SharedString::from(tb.name.clone())),
                );
            for c in &cols {
                card = card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_1()
                        .text_size(ms.tiny() * z)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(if c.primary { t.accent() } else { t.fg() })
                                .child(SharedString::from(c.name.clone())),
                        )
                        .children(c.points_at.as_ref().map(|target| {
                            div()
                                .flex_none()
                                .text_color(t.accent())
                                .child(SharedString::from(format!("\u{2192} {target}")))
                        })),
                );
            }
            if hidden > 0 {
                card = card.child(
                    div()
                        .px_1()
                        .text_size(ms.tiny() * z)
                        .text_color(t.muted())
                        .child(SharedString::from(format!("+{hidden} more"))),
                );
            }
            let (name, cn) = (tb.name.clone(), conn.clone());
            let (dname, dschema) = (tb.name.clone(), tb.schema.clone());
            canvas_el = canvas_el.child(
                div()
                    .id(SharedString::from(format!("dbox-{tab_id}-{}", tb.name)))
                    .absolute()
                    .left(px(x * z))
                    .top(px(y * z))
                    .cursor_pointer()
                    // DRAG moves it: a generated layout is a starting point,
                    // and the one thing somebody always wants is to move two
                    // boxes apart.
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                            if let Some(dd) = this
                                .tabs
                                .iter_mut()
                                .find(|x| x.id == tab_id)
                                .and_then(|x| x.diagram.as_mut())
                            {
                                dd.drag = Some((
                                    name.clone(),
                                    f32::from(ev.position.x),
                                    f32::from(ev.position.y),
                                ));
                            }
                            cx.notify();
                        }),
                    )
                    // And a DOUBLE click opens the table, which is what a
                    // diagram is usually a way of finding.
                    .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, _, cx| {
                        if ev.click_count() >= 2 {
                            this.open_object(&cn, &dname, dschema.as_deref(), "table", cx);
                        }
                    }))
                    .child(card),
            );
        }

        div()
            .flex()
            .flex_col()
            .size_full()
            .child(head)
            .child(
                div()
                    .id(SharedString::from(format!("dcanvas-{tab_id}")))
                    .flex_1()
                    .min_h_0()
                    .overflow_scroll()
                    .p_2()
                    // The drag is followed HERE rather than on the box, so a
                    // pointer that outran the box still moves it — which at a
                    // fast drag is most of the time.
                    .on_mouse_move(cx.listener(move |this, ev: &gpui::MouseMoveEvent, _, cx| {
                        let Some(dd) = this
                            .tabs
                            .iter_mut()
                            .find(|x| x.id == tab_id)
                            .and_then(|x| x.diagram.as_mut())
                        else {
                            return;
                        };
                        let Some((name, px0, py0)) = dd.drag.clone() else { return };
                        let (nx, ny) = (f32::from(ev.position.x), f32::from(ev.position.y));
                        let zoom = dd.zoom.max(0.01);
                        let at = places.get(&name).copied().unwrap_or((0.0, 0.0));
                        if let Some(tb) = dd.tables.iter_mut().find(|x| x.name == name) {
                            // In DIAGRAM coordinates, which is what `at`
                            // holds: dividing by the zoom is what makes a drag
                            // at 50% move the box by what the pointer did
                            // rather than by twice it.
                            tb.at = (
                                (at.0 + (nx - px0) / zoom).max(0.0),
                                (at.1 + (ny - py0) / zoom).max(0.0),
                            );
                        }
                        dd.drag = Some((name, nx, ny));
                        cx.notify();
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            if let Some(dd) = this
                                .tabs
                                .iter_mut()
                                .find(|x| x.id == tab_id)
                                .and_then(|x| x.diagram.as_mut())
                            {
                                dd.drag = None;
                            }
                            cx.notify();
                        }),
                    )
                    .child(canvas_el),
            )
            .into_any_element()
    }

    /// Put the diagram's references on the clipboard.
    ///
    /// As `table.column \u{2192} table.column` lines rather than as SQL: the
    /// constraints already exist, so `ALTER TABLE … ADD FOREIGN KEY` would be
    /// a set of statements that fail on the database they were read from. What
    /// is useful is the list — for a note, a message, a review.
    fn copy_references(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(d) = self
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .and_then(|t| t.diagram.as_ref())
        else {
            return;
        };
        let edges = crate::diagram::edges(&d.tables);
        if edges.is_empty() {
            self.toast(self.tr("toast.no_refs").to_string(), true);
            return;
        }
        let text = edges
            .iter()
            .map(|e| format!("{}.{} \u{2192} {}", e.from, e.from_col, e.to))
            .collect::<Vec<_>>()
            .join("\n");
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.toast(format!("{} reference(s) copied", edges.len()), false);
    }

    /// A script tab: the body above, what it printed below.
    ///
    /// The output is UNDER the body rather than beside it, because a script's
    /// lines are long — a shell command's error carries a path — and a column
    /// half the window wide would wrap every one of them.
    fn script_el(&self, tab: &Tab, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = self.t();
        let ms = self.scale;
        let Some(sc) = tab.script.as_ref() else {
            return div().into_any_element();
        };
        let tab_id = tab.id;
        let running = sc.run_id.is_some();

        let mut head = div().flex().items_center().gap_2().px_2().py_1().child(
            div().child(self.small(
                if sc.name.is_empty() { "(unsaved)".to_string() } else { sc.name.clone() },
                t.title(),
            )),
        );
        for l in crate::workspace::SCRIPT_LANGS {
            let on = sc.lang == *l;
            head = head.child(chip(t, ms, format!("sl-{tab_id}-{l}"), *l, on).on_click(
                cx.listener(move |this, _, _, cx| {
                    if let Some(tb) = this.tabs.iter_mut().find(|x| x.id == tab_id) {
                        if let Some(sc) = tb.script.as_mut() {
                            sc.lang = l.to_string();
                        }
                    }
                    cx.notify();
                }),
            ));
        }
        // WHOSE it is, said rather than implied: a global script edited from
        // one connection's panel is still every connection's script.
        head = head.child(self.small(
            if sc.conn.is_empty() {
                self.lang.tr("script.global").to_string()
            } else {
                sc.conn.clone()
            },
            t.muted(),
        ));
        head = head.child(div().flex_1());
        head = head.child(if running {
            btn(t, ms, format!("sc-cancel-{tab_id}"), self.tr("script.cancel"), Btn::Danger)
                .on_click(cx.listener(move |this, _, _, cx| this.cancel_script(tab_id, cx)))
        } else {
            btn(t, ms, format!("sc-run-{tab_id}"), self.tr("script.run"), Btn::Primary)
                .on_click(cx.listener(move |this, _, _, cx| this.run_script(tab_id, cx)))
        });
        head = head.child(
            btn(t, ms, format!("sc-save-{tab_id}"), self.tr("script.save"), Btn::Secondary)
                .on_click(cx.listener(move |this, _, _, cx| this.save_script(tab_id, cx))),
        );

        let mut body = div().flex().flex_col().size_full().child(head);
        if let Some(ed) = self.editors.get(&tab.id) {
            body = body.child(div().px_2().pb_1().text_size(ms.body()).child(ed.clone()));
        }

        let mut out = crate::widgets::scroll(SharedString::from(format!("sc-out-{tab_id}")))
            .outer(|d| d.px_2().border_t_1().border_color(t.border()));
        if sc.out.is_empty() && !running {
            out = out.child(self.small(
                if sc.ended.is_some() {
                    self.lang.tr("script.silent").to_string()
                } else {
                    String::new()
                },
                t.muted(),
            ));
        }
        for (err, line) in &sc.out {
            out = out.child(
                div()
                    .text_size(ms.small())
                    // stderr is a WARNING, not an error: a script writing to
                    // stderr is a script talking, and only its exit status says
                    // whether it went wrong.
                    .text_color(if *err { t.warning() } else { t.fg() })
                    .child(SharedString::from(line.clone())),
            );
        }
        if running {
            out = out.child(self.small(self.lang.tr("script.running"), t.accent()));
        }
        if let Some(said) = &sc.ended {
            out = out.child(self.small(said.clone(), t.muted()));
        }
        body.child(out).into_any_element()
    }

    fn board_el(&self, tab: &Tab, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = self.t();
        let ms = self.scale;
        let Some(b) = tab.board.as_ref() else {
            return div().into_any_element();
        };
        let tab_id = tab.id;
        let cols = b.columns.max(1) as f32;
        let row_h = ms.base() * 4.0;

        let mut top = div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_1()
            .bg(t.panel())
            .border_b_1()
            .border_color(t.border())
            ;
        let editing = b.editing;
        // A board that has never been saved has no name, and the box is the
        // only way to give it one — so it is shown whenever the name is empty,
        // not only while arranging.
        if editing || b.name.is_empty() {
            top = top
                .child(div().w(px(ms.base() * 12.0)).child(self.field(ms.small(), self.board_name.clone())))
                .child(
                    btn(t, ms, "board-rename", self.tr("board.name_it"), Btn::Link)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let n = this.board_name.read(cx).text().trim().to_string();
                            if n.is_empty() {
                                this.toast("a dashboard needs a name", true);
                                return;
                            }
                            if let Some(bd) = this.board_mut(tab_id) {
                                bd.name = n.clone();
                                bd.dirty = true;
                            }
                            if let Some(tb) = this.tabs.iter_mut().find(|x| x.id == tab_id) {
                                tb.title = n;
                            }
                            cx.notify();
                        })),
                );
        } else {
            top = top.child(
                div()
                    .text_size(ms.heading())
                    .text_color(t.title())
                    .child(SharedString::from(b.name.clone())),
            );
        }
        top = top.child(
            chip(
                t,
                ms,
                "board-edit",
                if editing { self.tr("board.done") } else { self.tr("board.arrange") },
                editing,
            )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(bd) = this.board_mut(tab_id) {
                        bd.editing = !bd.editing;
                        bd.selected = None;
                    }
                    cx.notify();
                })),
        );
        if editing {
            for (label, kind) in [
                ("+ chart", TileKind::Chart),
                ("+ divider", TileKind::Divider),
                ("+ text", TileKind::Text),
            ] {
                top = top.child(
                    btn(t, ms, format!("add-{label}"), label, Btn::Link)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.board_add(tab_id, kind);
                            cx.notify();
                        })),
                );
            }
        }
        top = top
            .child(div().flex_1())
            .child(
                btn(t, ms, "board-refresh", format!("\u{f021}  {}", self.tr("result.refresh")), Btn::Link)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.run_board(tab_id);
                        cx.notify();
                    })),
            )
            .child(
                chip(t, ms, "board-save", if b.dirty { self.tr("board.save") } else { self.tr("board.saved") }, b.dirty)
                    .on_click(cx.listener(move |this, _, _, cx| this.save_board(tab_id, cx))),
            );

        // The shared time range. One range, every chart on the board, and the
        // tiles that could not take it say so on themselves.
        let mut timebar = div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_1()
            .bg(t.status())
            .child(self.small(self.tr("board.time"), t.muted()))
            // Real widths: a text field with none collapses to nothing, and the
            // three of them drew on top of one another.
            .child(div().w(px(ms.base() * 9.0)).flex_none().child(self.field(ms.small(), self.board_time_col.clone())))
            .child(self.small(self.tr("board.from"), t.muted()))
            .child(div().w(px(ms.base() * 9.0)).flex_none().child(self.field(ms.small(), self.board_time_from.clone())))
            .child(self.small(self.tr("board.to"), t.muted()))
            .child(div().w(px(ms.base() * 9.0)).flex_none().child(self.field(ms.small(), self.board_time_to.clone())))
            .child(
                btn(t, ms, "board-time-apply", self.tr("board.apply"), Btn::Link)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.board_apply_time(tab_id, cx);
                    })),
            );
        // The windows anybody actually asks for. Typing two timestamps to see
        // the last hour is how the wrong hour gets asked for.
        for (label, secs) in [
            ("15m", 900u64),
            ("1h", 3_600),
            ("6h", 21_600),
            ("24h", 86_400),
            ("7d", 604_800),
        ] {
            timebar = timebar.child(
                btn(t, ms, format!("board-win-{label}"), label, Btn::Quiet).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.board_preset_time(tab_id, secs, cx);
                    },
                )),
            );
        }
        timebar = timebar.child(self.small(self.tr("board.every"), t.muted()));
        for (label, every) in [
            ("off", None),
            ("10s", Some(Duration::from_secs(10))),
            ("60s", Some(Duration::from_secs(60))),
            ("5m", Some(Duration::from_secs(300))),
        ] {
            let on = b.refresh_every == every;
            timebar = timebar.child(
                chip(t, ms, format!("board-every-{label}"), label, on).on_click(cx.listener(
                    move |this, _, _, cx| {
                        if let Some(bd) = this.board_mut(tab_id) {
                            bd.refresh_every = every;
                            // From NOW, so choosing an interval does not fire
                            // one immediately on top of the run that is already
                            // on screen.
                            bd.refreshed_at = Some(Instant::now());
                        }
                        cx.notify();
                    },
                )),
            );
        }
        if b.dash.time.is_some() {
            timebar = timebar.child(
                btn(t, ms, "board-time-clear", self.tr("board.clear"), Btn::Quiet)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(bd) = this.board_mut(tab_id) {
                            bd.dash.time = None;
                            bd.dirty = true;
                        }
                        this.run_board(tab_id);
                        cx.notify();
                    })),
            );
        }
        // How many charts the range did NOT reach. Counted and SAID, because a
        // range that silently applies to four charts out of six is worse than
        // one that says which two it missed.
        if b.dash.time.is_some() {
            let missed = b
                .dash
                .tiles
                .iter()
                .enumerate()
                .filter(|(i, tl)| {
                    tl.kind == TileKind::Chart
                        && b.panes.get(i).map(|p| p.fit) != Some(TimeFit::Applied)
                })
                .count();
            if missed > 0 {
                timebar = timebar.child(self.small(
                    format!("{missed} chart(s) are NOT time-filtered — their statement has no {{{{time}}}} in it"),
                    t.warning(),
                ));
            }
        }

        // What the selected tile is, and the two things that can be done to it:
        // say what it shows, and take it off the board.
        let mut selected_row = None;
        if editing {
            if let Some(i) = b.selected {
                if let Some(tile) = b.dash.tiles.get(i) {
                    let mut row = div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_1()
                        .bg(t.raised())
                        .child(self.small(
                            match tile.kind {
                                TileKind::Chart => format!("chart tile \u{2014} {}", tile.chart),
                                TileKind::Divider => "divider".to_string(),
                                TileKind::Text => "text tile".to_string(),
                            },
                            t.muted(),
                        ));
                    if tile.kind != TileKind::Divider {
                        row = row
                            .child(div().w(px(ms.base() * 16.0)).child(self.field(ms.small(), self.tile_text.clone())))
                            .child(
                                btn(t, ms, "tile-set-text", self.tr("ui.save"), Btn::Link)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let txt = this.tile_text.read(cx).text().to_string();
                                        if let Some(bd) = this.board_mut(tab_id) {
                                            if let Some(tl) = bd.dash.tiles.get_mut(i) {
                                                tl.text = txt;
                                                bd.dirty = true;
                                            }
                                        }
                                        cx.notify();
                                    })),
                            );
                    }
                    // Which saved chart this tile shows, chosen by NAME from the
                    // charts that exist — so a tile cannot come to name one that
                    // does not.
                    if tile.kind == TileKind::Chart {
                        for c in &b.charts {
                            let on = c.name == tile.chart;
                            let name = c.name.clone();
                            row = row.child(
                                chip(t, ms, format!("pick-{}", c.name), c.name.clone(), on)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(bd) = this.board_mut(tab_id) {
                                            if let Some(tl) = bd.dash.tiles.get_mut(i) {
                                                tl.chart = name.clone();
                                                bd.dirty = true;
                                            }
                                        }
                                        this.run_board(tab_id);
                                        cx.notify();
                                    })),
                            );
                        }
                    }
                    row = row.child(div().flex_1()).child(
                        btn(t, ms, "tile-remove", self.tr("board.remove"), Btn::Danger)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(bd) = this.board_mut(tab_id) {
                                    bd.remove(i);
                                }
                                this.run_board(tab_id);
                                cx.notify();
                            })),
                    );
                    selected_row = Some(row);
                }
            }
        }

        let mut canvas = div().relative().w_full().p_2();
        if b.dash.tiles.is_empty() {
            canvas = canvas.child(
                div().p_3().child(self.small(
                    self.tr("board.empty"),
                    t.muted(),
                )),
            );
        }
        for (i, tile) in b.dash.tiles.iter().enumerate() {
            canvas = canvas.child(self.tile_el(tab_id, b, i, tile, cols, row_h, &tab.driver, cx));
        }

        let mut out = div().flex().flex_col().size_full().child(top).child(timebar);
        if let Some(row) = selected_row {
            out = out.child(row);
        }
        if let Some(stale) = &b.stale {
            out = out.child(
                div()
                    .px_3()
                    .py_1()
                    .bg(t.status())
                    .child(self.small(stale.clone(), t.warning())),
            );
        }
        out.child(div().id("board-canvas").flex_1().overflow_y_scroll().child(canvas))
            .into_any_element()
    }

    /// One tile.
    #[allow(clippy::too_many_arguments)]
    fn tile_el(
        &self,
        tab_id: u64,
        b: &Board,
        i: usize,
        tile: &Tile,
        cols: f32,
        row_h: f32,
        driver: &str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let t = self.t();
        let ms = self.scale;
        let selected = b.selected == Some(i);
        let editing = b.editing;
        // Stateful from the start: `.id()` changes a `Div` into a
        // `Stateful<Div>`, so adding it later in an `if` cannot be an
        // assignment back to the same binding.
        let mut el = div()
            .id(SharedString::from(format!("tile-{tab_id}-{i}")))
            .absolute()
            .left(gpui::relative(tile.x as f32 / cols))
            .top(px(tile.y as f32 * row_h))
            .w(gpui::relative(tile.w as f32 / cols))
            .h(px(tile.h as f32 * row_h))
            // The gutter is padding, not a gap in the grid: one division to get
            // a tile's place, and two tiles side by side still meet exactly.
            .p(px(ms.gutter()));

        let mut inner = div()
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .bg(t.panel())
            .border_1()
            .border_color(if selected { t.accent() } else { t.border() });

        match tile.kind {
            TileKind::Divider => {
                inner = div()
                    .flex()
                    .items_center()
                    .size_full()
                    .bg(t.base())
                    // `divider`, not `border`: a rule drawn in the box-edge
                    // colour vanishes into the base on half the palettes, and a
                    // divider nobody can see is a tile that looks empty.
                    .child(div().w_full().h(px(1.0)).bg(if selected {
                        t.accent()
                    } else {
                        t.divider()
                    }));
            }
            TileKind::Text => {
                let empty = tile.text.is_empty();
                inner = inner.bg(t.base()).child(
                    div()
                        .p_2()
                        .text_size(ms.body())
                        // A tile with nothing in it says what to do, in the
                        // quiet ink — the hint read as the heading itself when
                        // it was drawn in the ordinary one.
                        .text_color(if empty { t.disabled() } else { t.fg() })
                        .when(empty, |d| d.italic())
                        .child(SharedString::from(if empty {
                            self.lang.tr("board.text_hint").to_string()
                        } else {
                            tile.text.clone()
                        })),
                );
            }
            TileKind::Chart => {
                let heading = if tile.text.is_empty() { tile.chart.clone() } else { tile.text.clone() };
                let pane = b.panes.get(&i);
                let mut head = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .bg(t.header_bg())
                    .child(
                        div()
                            .flex_1()
                            .text_size(ms.small())
                            .text_color(t.header_fg())
                            .child(SharedString::from(heading)),
                    );
                // The honest label on a tile the range did not reach. Shown
                // only when there IS a range: "not time-filtered" on a board
                // with no range is noise about a thing nobody asked for.
                if b.dash.time.is_some() {
                    if let Some(note) = pane.and_then(|p| p.fit.note(driver)) {
                        head = head.child(
                            div()
                                .text_size(ms.tiny())
                                .text_color(t.warning())
                                .child(SharedString::from(note)),
                        );
                    }
                }
                // HOW the saved chart is drawn, looked up by the name the
                // tile points at. A chart saved as a line that appeared on a
                // board as bars would be the same chart twice over in two
                // shapes, and the board is the place somebody chose the shape
                // for.
                let conn = self
                    .tabs
                    .iter()
                    .find(|t| t.id == tab_id)
                    .map(|t| t.conn_name.clone())
                    .unwrap_or_default();
                let kind = self
                    .charts_for(&conn)
                    .iter()
                    .find(|c| c.name == tile.chart)
                    .map(|c| crate::chart::Kind::from_key(&c.kind))
                    .unwrap_or_default();
                inner = inner.child(head).child(self.tile_chart_el(pane, kind, ms, &t));
            }
        }

        el = el.child(inner);

        if editing {
            let mode_move = DragMode::Move;
            el = el
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        let pos = (f32::from(ev.position.x), f32::from(ev.position.y));
                        this.board_drag_start(tab_id, i, mode_move, pos);
                        cx.notify();
                    }),
                )
                // The resize grip, in the corner, and OUTSIDE the move handler
                // so a drag that starts on it resizes instead of moving.
                .child(
                    div()
                        .id(SharedString::from(format!("grip-{tab_id}-{i}")))
                        .absolute()
                        .right(px(ms.gutter()))
                        .bottom(px(ms.gutter()))
                        .w(px(ms.base()))
                        .h(px(ms.base()))
                        .bg(t.accent())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                let pos = (f32::from(ev.position.x), f32::from(ev.position.y));
                                this.board_drag_start(tab_id, i, DragMode::Resize, pos);
                                cx.notify();
                            }),
                        ),
                );
        }
        el.into_any_element()
    }

    /// The saved charts of one connection, or nothing when it is not open.
    fn charts_for(&self, conn: &str) -> &[SavedChart] {
        self.live(conn).map(|l| l.charts.as_slice()).unwrap_or(&[])
    }

    /// What is inside a chart tile. The same rules as the chart view: a
    /// measurement is a column whose every non-null value is a number, a missing
    /// value is drawn as NOTHING rather than as a bar of zero, and the axis
    /// includes zero.
    fn tile_chart_el(
        &self,
        pane: Option<&Pane>,
        kind: crate::chart::Kind,
        ms: Metrics,
        t: &Theme,
    ) -> gpui::AnyElement {
        let Some(pane) = pane else {
            return div()
                .flex_1()
                .p_2()
                .child(self.small(self.tr("ui.not_loaded"), t.muted()))
                .into_any_element();
        };
        if let Some(e) = &pane.error {
            return div()
                .flex_1()
                .p_2()
                .text_size(ms.small())
                .text_color(t.error())
                .child(SharedString::from(e.clone()))
                .into_any_element();
        }
        if pane.state == RunState::Running {
            return div()
                .flex_1()
                .p_2()
                .child(self.small(self.tr("ui.running"), t.muted()))
                .into_any_element();
        }
        let shape = match ChartShape::of(&pane.columns, &pane.rows) {
            Ok(s) => s,
            Err(why) => {
                return div()
                    .flex_1()
                    .p_2()
                    .child(self.small(why, t.muted()))
                    .into_any_element()
            }
        };
        let col = shape.values[0];
        let (lo, hi) = value_range(&pane.rows, col);
        // A TILE is a few centimetres tall, so it gets the shape and nothing
        // else: no axis labels, no ticks, no hover. Those need room, and a
        // ruler drawn in a space too small to read it is just noise over the
        // data. The full chart in a tab has all three.
        if kind != crate::chart::Kind::Bars {
            let values: Vec<Option<f64>> = pane
                .rows
                .iter()
                .map(|r| r.get(col).and_then(|x| x.as_f64()))
                .collect();
            return self.spark_el(values, kind, lo, hi, t);
        }
        let span = hi - lo;
        let mut bars = div().flex().flex_col().flex_1().overflow_hidden().px_2().py_1().gap(px(1.0));
        for r in 0..pane.rows.len().min(24) {
            let v = pane.rows.get(r).and_then(|row| row.get(col)).and_then(|x| x.as_f64());
            let frac = v.map(|n| ((n - lo) / span).clamp(0.0, 1.0)).unwrap_or(0.0);
            bars = bars.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .h(px(ms.base()))
                    .child(self.line(
                        bar_label_of(&pane.rows, 0, &shape, r),
                        ms.tiny(),
                        t.muted(),
                        ms.base() * 6.0,
                    ))
                    .child(
                        div().flex_1().h_full().child(
                            div()
                                .h_full()
                                .w(gpui::relative(frac as f32))
                                .bg(if v.is_some() { t.accent() } else { t.panel() }),
                        ),
                    ),
            );
        }
        bars.into_any_element()
    }

    fn chart_el(&self, tab: &Tab, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = self.t();
        let ms = self.scale;
        let shape = match ChartShape::of(&tab.columns, &tab.rows) {
            Ok(s) => s,
            // Say WHY there is no chart. "No chart" on its own reads as a bug.
            Err(why) => {
                return div()
                    .flex()
                    .flex_col()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .child(div().text_color(t.muted()).child(SharedString::from(why)))
                    .child(self.small(
                        self.tr("chart.needs"),
                        t.muted(),
                    ))
                    .into_any_element();
            }
        };

        let tab_id = tab.id;
        // A saved chart names its measurement. Match it by NAME here, so a
        // statement that gained or reordered a column still measures what the
        // chart was saved measuring — and falls back visibly rather than
        // drawing a different column under the old name.
        let by_name = tab.chart_measure.as_ref().and_then(|m| {
            shape
                .values
                .iter()
                .copied()
                .find(|&i| tab.columns.get(i).map(|c| &c.name) == Some(m))
        });
        let chosen = tab
            .chart_col
            .filter(|c| shape.values.contains(c))
            .or(by_name)
            .unwrap_or(shape.values[0]);

        // HOW it is drawn, and then WHICH measurement.
        let mut picker = div().flex().items_center().gap_2().px_3().py_1();
        for k in crate::chart::Kind::all() {
            let on = tab.chart_kind == k;
            picker = picker.child(
                chip(t, ms, format!("ck-{tab_id}-{}", k.key()), k.key(), on).on_click(
                    cx.listener(move |this, _, _, cx| {
                        if let Some(tb) = this.tabs.iter_mut().find(|x| x.id == tab_id) {
                            tb.chart_kind = k;
                        }
                        cx.notify();
                    }),
                ),
            );
        }
        picker = picker.child(div().w(px(ms.base())));
        if shape.values.len() > 1 {
            picker = picker.child(self.small(self.tr("ui.measure"), t.muted()));
            for &i in &shape.values {
                let on = i == chosen;
                let name = tab.columns.get(i).map(|c| c.name.clone()).unwrap_or_default();
                picker = picker.child(
                    chip(t, ms, format!("ch-{tab_id}-{i}"), name, on)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(tb) = this.tabs.iter_mut().find(|x| x.id == tab_id) {
                                tb.chart_col = Some(i);
                            }
                            cx.notify();
                        })),
                );
            }
        }

        let (lo, hi) = value_range(&tab.rows, chosen);
        // Everything but bars is drawn on a canvas: the shapes are lines,
        // areas, points and arcs, and a `div` cannot be any of those.
        if tab.chart_kind != crate::chart::Kind::Bars {
            return div()
                .flex()
                .flex_col()
                .size_full()
                .child(picker)
                .child(self.chart_canvas(tab, &shape, chosen, lo, hi, cx))
                .into_any_element();
        }
        let span = hi - lo;
        let mut bars = div().flex().flex_col().flex_1().overflow_hidden().px_3().py_1().gap(px(2.0));
        // Only what fits is drawn, and the count below says how many there are:
        // a chart of two hundred bars three pixels wide is not a chart.
        let shown = tab.rows.len().min(40);
        for r in 0..shown {
            let v = tab.rows.get(r).and_then(|row| row.get(chosen)).and_then(|x| x.as_f64());
            let frac = v.map(|n| ((n - lo) / span).clamp(0.0, 1.0)).unwrap_or(0.0);
            let label = bar_label(tab, &shape, r);
            bars = bars.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(px(ms.chart_row_h()))
                    .child(
                        // CUT, with the whole label on hover. A category whose
                        // name is longer than the column ran over the bar it
                        // belongs to, so the chart read as one block of text.
                        self.line_tip(
                            label,
                            ms.small(),
                            t.muted(),
                            ms.base() * 11.5,
                            format!("barl-{}-{r}", tab.id),
                        ),
                    )
                    .child(
                        div().flex_1().h_full().child(
                            div()
                                .h_full()
                                .w(gpui::relative(frac as f32))
                                // A missing measurement is drawn as NOTHING, not
                                // as a bar of zero: "no value" and "zero" are
                                // different answers.
                                .bg(if v.is_some() { t.accent() } else { t.panel() }),
                        ),
                    )
                    .child(
                        div()
                            .w(px(ms.base() * 8.0))
                            .flex_none()
                            .truncate()
                            // To the RIGHT, like every other number in this
                            // client: a column of measurements lines up by
                            // place value or it is read one at a time.
                            .text_right()
                            .text_size(ms.small())
                            .text_color(if v.is_some() { t.fg() } else { t.null_fg() })
                            .when(v.is_none(), |d| d.italic())
                            .child(SharedString::from(match v {
                                Some(n) => format!("{n}"),
                                None => "NULL".into(),
                            })),
                    ),
            );
        }

        let footer = self.small(
            format!(
                "{}\u{2013}{} of {} loaded row(s) \u{2014} axis from {lo} to {hi}",
                if shown == 0 { 0 } else { 1 },
                shown,
                tab.rows.len()
            ),
            t.muted(),
        );

        div()
            .flex()
            .flex_col()
            .size_full()
            .child(picker)
            .child(bars)
            .child(div().px_3().py_1().child(footer))
            .into_any_element()
    }

    /// The shape alone, for a tile: no axis, no ticks, no hover.
    fn spark_el(
        &self,
        values: Vec<Option<f64>>,
        kind: crate::chart::Kind,
        lo: f64,
        hi: f64,
        t: &Theme,
    ) -> gpui::AnyElement {
        let picked = crate::chart::sample(values.len(), crate::chart::MAX_POINTS);
        let vals: Vec<Option<f64>> = picked.iter().filter_map(|&i| values.get(i).copied()).collect();
        let (axis_lo, axis_hi) = if lo >= 0.0 { (0.0, hi.max(0.0)) } else { (lo, hi) };
        let span = if (axis_hi - axis_lo).abs() < f64::EPSILON { 1.0 } else { axis_hi - axis_lo };
        let linec = t.series(0);
        let fillc = Theme::mix(t.series(0), t.base(), 0.75);
        let slice_colors: Vec<gpui::Rgba> = (0..vals.len().min(64)).map(|i| t.series(i)).collect();
        div()
            .flex_1()
            .min_h_0()
            .p_1()
            .child(
                gpui::canvas(
                    move |_b, _w, _cx| {},
                    move |bounds, _p, window, _cx| {
                        let (w, h) =
                            (f32::from(bounds.size.width), f32::from(bounds.size.height));
                        if w <= 1.0 || h <= 1.0 {
                            return;
                        }
                        let x0 = f32::from(bounds.origin.x);
                        let y0 = f32::from(bounds.origin.y);
                        let y_of =
                            |v: f64| y0 + h - ((v - axis_lo) / span * h as f64) as f32;
                        if kind == crate::chart::Kind::Pie {
                            let nums: Vec<f64> = vals.iter().map(|v| v.unwrap_or(0.0)).collect();
                            let (cx0, cy0) = (x0 + w / 2.0, y0 + h / 2.0);
                            let r = (w.min(h) / 2.0) * 0.9;
                            for (i, (start, sweep)) in
                                crate::chart::slices(&nums).iter().enumerate()
                            {
                                if *sweep <= 0.0 {
                                    continue;
                                }
                                let colour = slice_colors
                                    .get(i % slice_colors.len().max(1))
                                    .copied()
                                    .unwrap_or(linec);
                                let mut pb = gpui::PathBuilder::fill();
                                pb.move_to(gpui::point(px(cx0), px(cy0)));
                                let steps = ((*sweep * 180.0).ceil() as usize).max(2);
                                for s in 0..=steps {
                                    let turn = start + sweep * (s as f32 / steps as f32);
                                    let a = (turn - 0.25) * std::f32::consts::TAU;
                                    pb.line_to(gpui::point(
                                        px(cx0 + r * a.cos()),
                                        px(cy0 + r * a.sin()),
                                    ));
                                }
                                pb.close();
                                if let Ok(path) = pb.build() {
                                    window.paint_path(path, colour);
                                }
                            }
                            return;
                        }
                        let n = vals.len();
                        let gap = if n > 1 { w / (n - 1) as f32 } else { 0.0 };
                        let x_of =
                            |i: usize| if n > 1 { x0 + gap * i as f32 } else { x0 + w / 2.0 };
                        if kind == crate::chart::Kind::Area {
                            let mut pb = gpui::PathBuilder::fill();
                            let base = y_of(axis_lo.max(0.0).min(axis_hi));
                            let mut open = false;
                            for (i, v) in vals.iter().enumerate() {
                                match v {
                                    Some(num) => {
                                        let p = gpui::point(px(x_of(i)), px(y_of(*num)));
                                        if open {
                                            pb.line_to(p);
                                        } else {
                                            pb.move_to(gpui::point(px(x_of(i)), px(base)));
                                            pb.line_to(p);
                                            open = true;
                                        }
                                    }
                                    None => {
                                        if open {
                                            pb.line_to(gpui::point(
                                                px(x_of(i.saturating_sub(1))),
                                                px(base),
                                            ));
                                            pb.close();
                                            open = false;
                                        }
                                    }
                                }
                            }
                            if open {
                                pb.line_to(gpui::point(px(x_of(n - 1)), px(base)));
                                pb.close();
                            }
                            if let Ok(path) = pb.build() {
                                window.paint_path(path, fillc);
                            }
                        }
                        if matches!(kind, crate::chart::Kind::Line | crate::chart::Kind::Area) {
                            let mut pb = gpui::PathBuilder::stroke(px(2.0));
                            let mut open = false;
                            for (i, v) in vals.iter().enumerate() {
                                match v {
                                    Some(num) => {
                                        let p = gpui::point(px(x_of(i)), px(y_of(*num)));
                                        if open {
                                            pb.line_to(p);
                                        } else {
                                            pb.move_to(p);
                                            open = true;
                                        }
                                    }
                                    None => open = false,
                                }
                            }
                            if let Ok(path) = pb.build() {
                                window.paint_path(path, linec);
                            }
                        }
                        if kind == crate::chart::Kind::Scatter {
                            for (i, v) in vals.iter().enumerate() {
                                let Some(num) = v else { continue };
                                window.paint_quad(gpui::fill(
                                    gpui::Bounds {
                                        origin: gpui::point(
                                            px(x_of(i) - 2.0),
                                            px(y_of(*num) - 2.0),
                                        ),
                                        size: gpui::size(px(3.0), px(3.0)),
                                    },
                                    linec,
                                ));
                            }
                        }
                    },
                )
                .size_full(),
            )
            .into_any_element()
    }

    /// A line, an area, a scatter or a pie, drawn on a canvas.
    ///
    /// One function for the four of them because they share everything but the
    /// shape: the same sampling, the same axis, the same ticks, the same
    /// hover. Four functions would be four copies of the arithmetic, and the
    /// arithmetic is the part that has to agree with itself.
    fn chart_canvas(
        &self,
        tab: &Tab,
        shape: &ChartShape,
        chosen: usize,
        lo: f64,
        hi: f64,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let t = self.t();
        let ms = self.scale;
        let kind = tab.chart_kind;
        let tab_id = tab.id;
        // The rows that will be drawn. Sampled, and the LAST one always kept:
        // a line that stops short of the right edge reads as missing data.
        let picked = crate::chart::sample(tab.rows.len(), crate::chart::MAX_POINTS);
        let values: Vec<Option<f64>> = picked
            .iter()
            .map(|&r| tab.rows.get(r).and_then(|row| row.get(chosen)).and_then(|x| x.as_f64()))
            .collect();
        let labels: Vec<String> =
            picked.iter().map(|&r| crate::workspace::bar_label(tab, shape, r)).collect();

        // The AXIS. From zero where the values are all positive, because a bar
        // or an area that does not start at zero overstates every difference
        // in it; from `lo` otherwise, where zero is not on the picture at all.
        let (axis_lo, axis_hi) = if lo >= 0.0 && kind != crate::chart::Kind::Scatter {
            (0.0, hi.max(0.0))
        } else {
            (lo, hi)
        };
        let ticks = crate::chart::axis_ticks(axis_lo, axis_hi, 4);
        let span = if (axis_hi - axis_lo).abs() < f64::EPSILON { 1.0 } else { axis_hi - axis_lo };

        // What the pointer is over, if anything. Kept on the WORKSPACE rather
        // than recomputed while painting: the paint closure cannot read the
        // entity it is painting for.
        let at = self.chart_hover.filter(|(id, _)| *id == tab_id).map(|(_, i)| i);

        let (gridc, linec, fillc, dotc) =
            (t.divider(), t.series(0), Theme::mix(t.series(0), t.base(), 0.75), t.series(0));
        let slice_colors: Vec<gpui::Rgba> = (0..values.len().min(64)).map(|i| t.series(i)).collect();
        let vals = values.clone();
        let tickv = ticks.clone();
        let canvas = gpui::canvas(
            move |_bounds, _window, _cx| {},
            move |bounds, _prepaint, window, _cx| {
                let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                if w <= 1.0 || h <= 1.0 {
                    return;
                }
                let x0 = f32::from(bounds.origin.x);
                let y0 = f32::from(bounds.origin.y);
                let y_of = |v: f64| y0 + h - ((v - axis_lo) / span * h as f64) as f32;

                // The GRID, so a value can be read off the picture at all.
                for tv in &tickv {
                    let y = y_of(*tv);
                    if y < y0 - 1.0 || y > y0 + h + 1.0 {
                        continue;
                    }
                    window.paint_quad(gpui::fill(
                        gpui::Bounds {
                            origin: gpui::point(px(x0), px(y)),
                            size: gpui::size(px(w), px(1.0)),
                        },
                        gridc,
                    ));
                }

                if kind == crate::chart::Kind::Pie {
                    // A disc of sectors, each approximated by a fan of
                    // triangles: gpui draws filled paths, and an arc is a path
                    // with enough straight pieces that nobody can tell.
                    let nums: Vec<f64> = vals.iter().map(|v| v.unwrap_or(0.0)).collect();
                    let cx0 = x0 + w / 2.0;
                    let cy0 = y0 + h / 2.0;
                    let r = (w.min(h) / 2.0) * 0.86;
                    for (i, (start, sweep)) in crate::chart::slices(&nums).iter().enumerate() {
                        if *sweep <= 0.0 {
                            continue;
                        }
                        let colour = slice_colors
                            .get(i % slice_colors.len().max(1))
                            .copied()
                            .unwrap_or(linec);
                        let mut pb = gpui::PathBuilder::fill();
                        pb.move_to(gpui::point(px(cx0), px(cy0)));
                        // One straight piece per two degrees, and never fewer
                        // than two: a thin slice must still be a wedge.
                        let steps = ((*sweep * 180.0).ceil() as usize).max(2);
                        for s in 0..=steps {
                            let turn = start + sweep * (s as f32 / steps as f32);
                            // From the TOP, clockwise, which is where every
                            // pie in the world starts.
                            let a = (turn - 0.25) * std::f32::consts::TAU;
                            pb.line_to(gpui::point(px(cx0 + r * a.cos()), px(cy0 + r * a.sin())));
                        }
                        pb.close();
                        if let Ok(path) = pb.build() {
                            window.paint_path(path, colour);
                        }
                    }
                    return;
                }

                let n = vals.len();
                let gap = if n > 1 { w / (n - 1) as f32 } else { 0.0 };
                let x_of = |i: usize| if n > 1 { x0 + gap * i as f32 } else { x0 + w / 2.0 };

                if kind == crate::chart::Kind::Area {
                    // The area is drawn first and the line over it, so the
                    // line stays crisp where the fill is pale.
                    let mut pb = gpui::PathBuilder::fill();
                    let base = y_of(axis_lo.max(0.0).min(axis_hi));
                    let mut open = false;
                    for (i, v) in vals.iter().enumerate() {
                        match v {
                            Some(n) => {
                                let p = gpui::point(px(x_of(i)), px(y_of(*n)));
                                if open {
                                    pb.line_to(p);
                                } else {
                                    pb.move_to(gpui::point(px(x_of(i)), px(base)));
                                    pb.line_to(p);
                                    open = true;
                                }
                            }
                            // A GAP closes the shape rather than drawing
                            // across it: an area that spans a missing value
                            // claims a measurement nobody took.
                            None => {
                                if open {
                                    pb.line_to(gpui::point(px(x_of(i.saturating_sub(1))), px(base)));
                                    pb.close();
                                    open = false;
                                }
                            }
                        }
                    }
                    if open {
                        pb.line_to(gpui::point(px(x_of(n - 1)), px(base)));
                        pb.close();
                    }
                    if let Ok(path) = pb.build() {
                        window.paint_path(path, fillc);
                    }
                }

                if matches!(kind, crate::chart::Kind::Line | crate::chart::Kind::Area) {
                    // TWO pixels, not a derived length: this is the data's
                    // own line, and a line that thickened with the text size
                    // would bury a dense series at a large one.
                    let mut pb = gpui::PathBuilder::stroke(px(2.0));
                    let mut open = false;
                    for (i, v) in vals.iter().enumerate() {
                        match v {
                            Some(n) => {
                                let p = gpui::point(px(x_of(i)), px(y_of(*n)));
                                if open {
                                    pb.line_to(p);
                                } else {
                                    pb.move_to(p);
                                    open = true;
                                }
                            }
                            None => open = false,
                        }
                    }
                    if let Ok(path) = pb.build() {
                        window.paint_path(path, linec);
                    }
                }

                if kind == crate::chart::Kind::Scatter {
                    // Little squares rather than circles: at three pixels a
                    // circle is a square anyway, and a quad is one draw call.
                    let d = 3.0;
                    for (i, v) in vals.iter().enumerate() {
                        let Some(n) = v else { continue };
                        window.paint_quad(gpui::fill(
                            gpui::Bounds {
                                origin: gpui::point(px(x_of(i) - d), px(y_of(*n) - d)),
                                size: gpui::size(px(d * 2.0), px(d * 2.0)),
                            },
                            dotc,
                        ));
                    }
                }

                // WHERE the pointer is, as a full-height rule: a tooltip with
                // no mark on the picture leaves it guessing which point it is
                // talking about.
                if let Some(i) = at.filter(|i| *i < n) {
                    window.paint_quad(gpui::fill(
                        gpui::Bounds {
                            origin: gpui::point(px(x_of(i)), px(y0)),
                            size: gpui::size(px(1.0), px(h)),
                        },
                        linec,
                    ));
                }
            },
        );

        // The ticks as TEXT, in a column down the left — painted text inside
        // the canvas would need the text system and a shaped line per tick,
        // and these are four labels in a fixed place.
        let mut axis = div().flex().flex_col().justify_between().w(px(ms.base() * 4.0)).flex_none();
        for tv in ticks.iter().rev() {
            axis = axis.child(
                div()
                    .text_size(ms.tiny())
                    .text_color(t.muted())
                    .text_right()
                    .child(SharedString::from(crate::chart::tick_label(*tv))),
            );
        }

        let hovered = at.and_then(|i| {
            let v = values.get(i)?;
            let l = labels.get(i)?;
            Some(match v {
                Some(n) => format!("{l}: {n}"),
                None => format!("{l}: NULL"),
            })
        });

        let count = values.len();
        let plot = div()
            .id(SharedString::from(format!("chart-plot-{tab_id}")))
            .flex_1()
            .h_full()
            .relative()
            .child(canvas.size_full())
            // The nearest point to the pointer, by x. See `chart::nearest`.
            .on_mouse_move(cx.listener(move |this, ev: &gpui::MouseMoveEvent, _, cx| {
                let Some(b) = this.chart_bounds else { return };
                let rel = f32::from(ev.position.x) - b.0;
                if let Some(i) = crate::chart::nearest(rel, count, b.1) {
                    if this.chart_hover != Some((tab_id, i)) {
                        this.chart_hover = Some((tab_id, i));
                        cx.notify();
                    }
                }
            }))
            .child(
                // The plot's own position, measured while it is laid out: the
                // mouse event carries a WINDOW coordinate and the nearest
                // point needs one relative to the plot.
                gpui::canvas(
                    move |bounds, _w, _cx| bounds,
                    {
                        let me = cx.entity().downgrade();
                        move |_b, bounds: gpui::Bounds<gpui::Pixels>, _w, cx| {
                            let _ = me.update(cx, |this: &mut Workspace, _| {
                                this.chart_bounds =
                                    Some((f32::from(bounds.origin.x), f32::from(bounds.size.width)));
                            });
                        }
                    },
                )
                .absolute()
                .size_full(),
            );

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .px_3()
            .py_1()
            .child(div().flex().flex_1().min_h_0().gap_1().child(axis).child(plot))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(self.small(
                        match &hovered {
                            Some(h) => h.clone(),
                            None => format!(
                                "{count} point(s) of {} loaded \u{2014} axis from {} to {}",
                                tab.rows.len(),
                                crate::chart::tick_label(axis_lo),
                                crate::chart::tick_label(axis_hi)
                            ),
                        },
                        if hovered.is_some() { t.fg() } else { t.muted() },
                    ))
                    .children((tab.rows.len() > count).then(|| {
                        // SAID, when not every row is drawn. A chart that
                        // quietly shows every tenth row is a chart that lies
                        // about the shape of the data.
                        self.small(
                            format!("every {}th row", tab.rows.len().div_ceil(count.max(1))),
                            t.warning(),
                        )
                    })),
            )
            .into_any_element()
    }

    /// The visual builder: choices in, a statement out.
    ///
    /// What comes out goes into the statement box above, where it can be read
    /// and edited before it runs — and when it runs it goes through everything
    /// else does, including the connection's policy. The builder is a way of
    /// WRITING a statement, not a way around the rules about running one.
    fn builder_el(&self, tab: &Tab, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = self.t();
        let ms = self.scale;
        let tab_id = tab.id;
        let ops = self.meta(&tab.driver).map(|m| m.builder_ops.clone()).unwrap_or_default();
        let mut body = div().flex().flex_col().flex_1().overflow_hidden().p_3().gap_1();

        if ops.is_empty() {
            return body
                .child(self.small(
                    format!("the {} driver has no builder — its statements are not SQL", tab.driver),
                    t.muted(),
                ))
                .into_any_element();
        }
        if tab.object.is_none() {
            return body
                .child(self.small(
                    self.tr("builder.needs_object"),
                    t.muted(),
                ))
                .into_any_element();
        }

        // ── columns ─────────────────────────────────────────────────────────
        body = body.child(self.section(&self.tr("ui.show")));
        let all = tab.builder.columns.is_empty();
        let mut cols_row = div().flex().flex_wrap().gap_2().child(
            chip(t, ms, "b-all", self.tr("ui.every_column"), all)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(tb) = this.tabs.iter_mut().find(|x| x.id == tab_id) {
                        tb.builder.columns.clear();
                    }
                    this.sync_builder(tab_id, cx);
                    cx.notify();
                })),
        );
        for c in &tab.meta_columns {
            let on = tab.builder.columns.contains(&c.name);
            let name = c.name.clone();
            cols_row = cols_row.child(
                chip(t, ms, format!("b-col-{}", c.name), c.name.clone(), on)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(tb) = this.tabs.iter_mut().find(|x| x.id == tab_id) {
                            match tb.builder.columns.iter().position(|x| *x == name) {
                                Some(i) => {
                                    tb.builder.columns.remove(i);
                                }
                                None => tb.builder.columns.push(name.clone()),
                            }
                        }
                        this.sync_builder(tab_id, cx);
                        cx.notify();
                    })),
            );
        }
        body = body.child(cols_row);

        // ── conditions ──────────────────────────────────────────────────────
        body = body.child(self.section(&self.tr("ui.where")));
        for (i, cond) in tab.builder.conds.iter().enumerate() {
            let mut row = div().flex().items_center().gap_2();
            // column
            let cur = cond.col.clone();
            row = row.child(
                div()
                    .id(SharedString::from(format!("b-cc-{i}")))
                    .w(px(ms.base() * 11.5))
                    .px_1()
                    .cursor_pointer()
                    .text_size(ms.small())
                    .text_color(t.fg())
                    .border_1()
                    .border_color(t.border())
                    .child(SharedString::from(if cur.is_empty() {
                        "pick a column".to_string()
                    } else {
                        cur
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.cycle_cond_column(tab_id, i);
                        this.sync_builder(tab_id, cx);
                        cx.notify();
                    })),
            );
            // operator
            let label = ops.get(cond.op).map(|o| o.label.clone()).unwrap_or_default();
            row = row.child(
                div()
                    .id(SharedString::from(format!("b-op-{i}")))
                    .w(px(ms.base() * 8.0))
                    .px_1()
                    .cursor_pointer()
                    .text_size(ms.small())
                    .text_color(t.accent())
                    .border_1()
                    .border_color(t.border())
                    .child(SharedString::from(label))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let n = this
                            .meta(&this.tabs.iter().find(|x| x.id == tab_id).map(|x| x.driver.clone()).unwrap_or_default())
                            .map(|m| m.builder_ops.len())
                            .unwrap_or(1)
                            .max(1);
                        if let Some(tb) = this.tabs.iter_mut().find(|x| x.id == tab_id) {
                            if let Some(c) = tb.builder.conds.get_mut(i) {
                                c.op = (c.op + 1) % n;
                            }
                        }
                        this.sync_builder(tab_id, cx);
                        cx.notify();
                    })),
            );
            // value, only where the operator takes one
            if ops.get(cond.op).map_or(true, |o| o.takes_value()) {
                if let Some(input) = self.inputs.get(&(tab_id, format!("b:{i}"))) {
                    row = row.child(div().w(px(ms.base() * 17.0)).child(self.field(ms.small(), input.clone())));
                }
            } else {
                row = row.child(div().w(px(ms.base() * 17.0)).child(self.small(self.tr("ui.takes_no_value"), t.muted())));
            }
            row = row.child(
                div()
                    .id(SharedString::from(format!("b-rm-{i}")))
                    .tooltip(self.tip("tip.remove_tile", None))
                    .hover(|d| d.bg(t.hover_mark()))
                    .px_1()
                    .cursor_pointer()
                                                            .child(self.action_el("\u{f00d}", t.muted()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(tb) = this.tabs.iter_mut().find(|x| x.id == tab_id) {
                            if i < tb.builder.conds.len() {
                                tb.builder.conds.remove(i);
                            }
                        }
                        this.sync_builder(tab_id, cx);
                        cx.notify();
                    })),
            );
            body = body.child(row);
        }
        body = body.child(
            btn(t, ms, "b-add", self.tr("ui.condition"), Btn::Link)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.add_condition(tab_id, cx);
                    cx.notify();
                })),
        );

        // ── order ───────────────────────────────────────────────────────────
        body = body.child(self.section(&self.tr("ui.order")));
        let order_label = match &tab.builder.order {
            Some((c, asc)) => format!("{c} {}", if *asc { "ascending" } else { "descending" }),
            None => "none".to_string(),
        };
        body = body.child(
            div()
                .id("b-order")
                .w(px(ms.base() * 21.5))
                .px_1()
                .cursor_pointer()
                .text_size(ms.small())
                .text_color(t.fg())
                .border_1()
                .border_color(t.border())
                .child(SharedString::from(order_label))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.cycle_order(tab_id);
                    this.sync_builder(tab_id, cx);
                    cx.notify();
                })),
        );

        body.child(self.small(
            self.tr("console.policy"),
            t.muted(),
        ))
        .into_any_element()
    }

    /// What the object IS: its columns, which of them identify a row, its
    /// indexes, and the engine's own CREATE statement where it has one.
    ///
    /// Every part of this comes from the engine; none of it is reconstructed
    /// here. A CREATE assembled from column metadata reads as authoritative and
    /// quietly drops constraints, defaults and storage clauses — so a driver
    /// that cannot ask its server for one says so instead.
    fn schema_el(&self, tab: &Tab, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = self.t();
        let ms = self.scale;
        let mut body = div().flex().flex_col().flex_1().overflow_hidden().p_3().gap_2();

        if tab.object.is_none() {
            return body
                .child(self.small(
                    self.tr("schema.not_object"),
                    t.muted(),
                ))
                .into_any_element();
        }

        body = body.child(self.section(&format!("{} ({})", self.tr("ui.columns"), tab.meta_columns.len())));
        if tab.meta_columns.is_empty() {
            body = body.child(self.small(self.tr("ui.not_answered"), t.muted()));
        }
        let conn = tab.conn_name.clone();
        for c in &tab.meta_columns {
            let mut row = div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().w(px(ms.base() * 15.5)).text_size(ms.body()).text_color(t.fg()).child(
                    SharedString::from(c.name.clone()),
                ))
                .child(div().w(px(ms.base() * 11.5)).child(self.small(c.type_name.clone(), t.muted())))
                .when(c.primary, |d| d.child(self.small(self.tr("ui.key"), t.accent())));
            // WHAT IT POINTS AT, and a way to go there.
            //
            // The thing a schema reader is usually after: `t_id` says nothing
            // and `\u{2192} t.id` says everything. Pressing it BROWSES the other
            // table rather than generating a join — a join needs a direction,
            // an alias and a decision about which columns, and none of those
            // is implied by clicking a reference.
            if let Some(r) = &c.references {
                let label = match &r.schema {
                    Some(sc) => format!("\u{2192} {sc}.{}.{}", r.table, r.column),
                    None => format!("\u{2192} {}.{}", r.table, r.column),
                };
                let (cn, table, schema) = (conn.clone(), r.table.clone(), r.schema.clone());
                row = row.child(
                    div()
                        .id(SharedString::from(format!("fk-{}-{}", tab.id, c.name)))
                        .px_1()
                        .cursor_pointer()
                        .hover(|d| d.bg(t.hover_mark()))
                        .child(self.small(label, t.accent()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_object(&cn, &table, schema.as_deref(), "table", cx);
                        })),
                );
            }
            // The same menu as the tree's, from the same target: a column is
            // a column wherever it is drawn, and two menus with two shapes
            // over one thing is how one of them falls behind.
            let (cn, tbl, sch, fld) = (
                conn.clone(),
                tab.object.as_ref().map(|(n, _)| n.clone()).unwrap_or_default(),
                tab.object.as_ref().and_then(|(_, s)| s.clone()),
                c.name.clone(),
            );
            body = body.child(
                div()
                    .id(SharedString::from(format!("schcol-{}-{}", tab.id, c.name)))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                            let ops = this.ddl_ops_for(&cn, lode_proto::DdlScope::Column);
                            if ops.is_empty() || tbl.is_empty() {
                                return;
                            }
                            this.open_menu(
                                crate::menu::Target::Field {
                                    conn: cn.clone(),
                                    table: tbl.clone(),
                                    schema: sch.clone(),
                                    field: fld.clone(),
                                    index: false,
                                    ops,
                                },
                                ev.position,
                                cx,
                            );
                        }),
                    )
                    .child(row),
            );
        }

        let keyed = tab.meta_columns.iter().any(|c| c.primary);
        body = body.child(self.small(
            if keyed {
                "a row here can be addressed exactly, so it can be edited".to_string()
            } else {
                "no key: a row here cannot be addressed exactly, so it is not editable".to_string()
            },
            if keyed { t.muted() } else { t.error() },
        ));

        if !tab.indexes.is_empty() {
            body = body.child(self.section(&format!("{} ({})", self.tr("ui.indexes"), tab.indexes.len())));
            for i in &tab.indexes {
                let mut tags = Vec::new();
                if i.primary {
                    tags.push("primary");
                }
                if i.unique {
                    tags.push("unique");
                }
                let (cn, tbl, sch, idx_name) = (
                    conn.clone(),
                    tab.object.as_ref().map(|(n, _)| n.clone()).unwrap_or_default(),
                    tab.object.as_ref().and_then(|(_, s)| s.clone()),
                    i.name.clone(),
                );
                body = body.child(
                    div()
                        .id(SharedString::from(format!("schidx-{}-{}", tab.id, i.name)))
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().w(px(ms.base() * 15.5)).text_size(ms.body()).text_color(t.fg()).child(
                            SharedString::from(i.name.clone()),
                        ))
                        .child(div().w(px(ms.base() * 18.5)).child(self.small(i.columns.join(", "), t.muted())))
                        .child(self.small(tags.join(" · "), t.accent()))
                        // An index has ONE change worth offering: dropping it.
                        // Creating one is a change to a COLUMN, which is where
                        // that item lives.
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                let ops = this.ddl_ops_for(&cn, lode_proto::DdlScope::Index);
                                if ops.is_empty() || tbl.is_empty() {
                                    return;
                                }
                                this.open_menu(
                                    crate::menu::Target::Field {
                                        conn: cn.clone(),
                                        table: tbl.clone(),
                                        schema: sch.clone(),
                                        field: idx_name.clone(),
                                        index: true,
                                        ops,
                                    },
                                    ev.position,
                                    cx,
                                );
                            }),
                        ),
                );
            }
        }

        if let Some(ddl) = &tab.ddl {
            body = body.child(self.section(&self.tr("ui.create")));
            // Scrolled to, not clipped. A CREATE statement with a wide column
            // list ran off the edge and the rest of it was simply unreachable —
            // the same loss as a grid column you cannot scroll to.
            body = body.child(
                div()
                    .id("schema-ddl")
                    .flex_1()
                    .overflow_scroll()
                    .child(
                        div()
                            // Not shrinkable, or the one long line is squeezed
                            // to the box instead of scrolling past it.
                            .flex_none()
                            .whitespace_nowrap()
                            .text_size(ms.small())
                            .text_color(t.fg())
                            .child(SharedString::from(ddl.clone())),
                    ),
            );
        }
        body.into_any_element()
    }

    /// One row, read downward — the only way to read a row with forty columns
    /// in it, and the place the clipboard buttons belong.
    fn detail_el(&self, tab: &Tab, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let i = tab.detail?;
        let row = tab.rows.get(i)?;
        let t = self.t();
        let ms = self.scale;

        let mut panel = div()
            .flex()
            .flex_col()
            .w(px(ms.base() * 27.0))
            .h_full()
            .bg(t.panel())
            .border_l_1()
            .border_color(t.border())
            .overflow_hidden();

        panel = panel.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .px_3()
                .py_1()
                .bg(t.header_bg())
                .child(
                    div()
                        .text_size(ms.small())
                        .text_color(t.header_fg())
                        .child(SharedString::from(format!("Row {}", tab.from + i + 1))),
                )
                .child(
                    div()
                        .id("detail-close")
                        .tooltip(self.tip("tip.close_detail", Some("esc")))
                        .hover(|d| d.bg(t.hover_mark()))
                        .px_1()
                        .cursor_pointer()
                                                                        .child(self.action_el("\u{f00d}", t.muted()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(tb) = this.tabs.get_mut(this.active) {
                                tb.detail = None;
                            }
                            cx.notify();
                        })),
                ),
        );

        let tab_id = tab.id;
        let editable = self.meta(&tab.driver).map_or(false, |m| m.caps.edit);
        let mut fields = div().flex().flex_col().flex_1().overflow_hidden().py_1();
        for (ci, c) in tab.columns.iter().enumerate() {
            let v = row.get(ci).unwrap_or(&serde_json::Value::Null);
            let null = v.is_null();
            let key_col = tab.meta_columns.iter().any(|m| m.name == c.name && m.primary);
            let editing_this = tab.editing == Some((i, ci));
            let can = editable && column_editable(tab, ci) && tab.pending_write.is_none();

            let label = div()
                .flex()
                .items_center()
                .gap_2()
                .child(self.small(c.name.clone(), t.header_fg()))
                .child(self.small(
                    crate::workspace::type_badge(v, Some(&c.type_name)),
                    t.muted(),
                ))
                // A key column says so. It is why it cannot be edited, and
                // saying it here is cheaper than a refusal later.
                .when(key_col, |d| d.child(self.small(self.tr("ui.key"), t.accent())));

            let value: gpui::AnyElement = if editing_this {
                // The same editor the tree uses — one definition, so the two
                // cannot come to disagree about what committing means.
                self.editor_el(tab_id, cx)
            } else {
                div()
                    .id(SharedString::from(format!("val-{tab_id}-{ci}")))
                    .text_size(ms.body())
                    // The same two marks the grid uses for an absent value:
                    // the null ink and italic. It was the ordinary muted ink
                    // here, which is also what a present-but-dim value gets.
                    .text_color(if null { t.null_fg() } else { t.fg() })
                    .when(null, |d| d.italic())
                    .when(can, |d| d.cursor_pointer().hover(|h| h.bg(t.hover_mark())))
                    .child(SharedString::from(
                        cell_text(v).unwrap_or_else(|| "NULL".to_string()),
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.begin_edit(tab_id, i, ci, cx);
                        cx.notify();
                    }))
                    .into_any_element()
            };

            fields = fields.child(
                div().flex().flex_col().px_3().py(px(2.0)).child(label).child(value),
            );
        }
        panel = panel.child(fields);


        // Copy as Query. See `copy_as_select` for why the client is allowed to
        // write SQL here: this goes to a person, not to a database.
        let sql = self.meta(&tab.driver).map_or(false, |m| m.caps.sql);
        let mut foot = div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_1()
            .border_t_1()
            .border_color(t.border());
        if sql {
            foot = foot
                .child(
                    btn(t, ms, "copy-select", self.tr("write.copy_select"), Btn::Link)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.copy_row(false, cx);
                            cx.notify();
                        })),
                )
                .child(
                    btn(t, ms, "copy-insert", self.tr("write.copy_insert"), Btn::Link)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.copy_row(true, cx);
                            cx.notify();
                        })),
                );
        } else {
            foot = foot.child(self.small(self.tr("ui.no_sql"), t.muted()));
        }
        if editable && tab.pending_write.is_none() {
            foot = foot.child(div().flex_1()).child(
                btn(t, ms, "row-delete", self.tr("write.delete_row"), Btn::Danger)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.propose_write(tab_id, i, Vec::new(), true, cx);
                        cx.notify();
                    })),
            );
        }
        Some(panel.child(foot).into_any_element())
    }

    /// The query bar: the driver's declared fields, or one statement box.
    ///
    /// Which one is NOT decided here — `is_structured` is true exactly when the
    /// engine sent a `query_form` for that driver. MongoDB sends four fields and
    /// the JSON each contributes; every SQL driver sends none and gets a box.
    fn query_bar(&self, tab: &Tab, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = self.t();
        let ms = self.scale;
        let meta = self.meta(&tab.driver);
        let structured = meta.map(|m| m.is_structured()).unwrap_or(false);
        let tab_id = tab.id;

        let mut bar = div()
            .flex()
            .items_center()
            .gap_2()
            .w_full()
            .px_3()
            .py_1()
            .bg(t.panel())
            .border_b_1()
            .border_color(t.border());

        if structured {
            for f in &meta.unwrap().query_form {
                let Some(input) = self.inputs.get(&(tab_id, f.key.clone())) else { continue };
                bar = bar.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(self.small(f.label.clone(), t.muted()))
                        // A limit box does not need the width a filter does.
                        .child(div().w(px(ms.base() * if f.key == "limit" { 4.5 } else { 15.5 })).child(self.field(ms.small(), input.clone()))),
                );
            }
        } else if let Some(ed) = self.editors.get(&tab_id) {
            // Its own row, full width: an editor three to sixteen lines tall
            // beside a Run button is a column of buttons down one side.
            bar = bar
                .flex_col()
                .child(
                    div()
                        .w_full()
                        .border_1()
                        .border_color(t.border())
                        .text_size(ms.small())
                        .child(ed.clone()),
                );
        }

        // A browse the tree produced can be narrowed. The fields come from the
        // DRIVER — it is the one that knows where a WHERE goes in its own
        // dialect, and which dialects have one at all.
        let browse = meta
            .filter(|_| tab.object.is_some())
            .map(|m| m.browse_form.clone())
            .unwrap_or_default();
        let mut narrow = div()
            .flex()
            .items_center()
            .gap_2()
            .w_full()
            .px_3()
            .py_1()
            .bg(t.panel())
            .border_b_1()
            .border_color(t.border());
        let has_narrow = !browse.is_empty();
        for f in &browse {
            let Some(input) = self.inputs.get(&(tab_id, format!("browse:{}", f.key))) else {
                continue;
            };
            narrow = narrow.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(self.small(f.label.clone(), t.muted()))
                    .child(div().w(px(ms.base() * 17.0)).child(self.field(ms.small(), input.clone()))),
            );
        }
        if has_narrow {
            narrow = narrow.child(div().flex_1()).child(self.small(
                self.tr("builder.above_runs"),
                t.muted(),
            ));
        }

        // The run button says what it does in this engine's words.
        let run_label = if structured { self.tr("result.find") } else { self.tr("result.run") };
        bar = bar.child(
            btn(t, ms, format!("run-{tab_id}"), format!("{run_label} (↵)"), Btn::Primary)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.sync_tab_from_inputs(tab_id, cx);
                    this.run_tab(tab_id, cx);
                    cx.notify();
                })),
        );

        // Paging, beside what it pages.
        let can_prev = tab.state == RunState::Done && tab.from > 0;
        let can_next = tab.state == RunState::Done && tab.has_more;
        bar = bar.child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .children(if can_prev {
                    Some(
                        btn(t, ms, "prev", "◀", Btn::Quiet)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.page_by(-1);
                                cx.notify();
                            }))
                            .into_any_element(),
                    )
                } else {
                    Some(crate::widgets::btn_off(t, ms, "◀", Btn::Quiet).into_any_element())
                })
                .child(self.small(
                    format!("{}–{}", tab.from + 1, tab.from + tab.rows.len()),
                    t.muted(),
                ))
                .children(if can_next {
                    Some(
                        btn(t, ms, "next", "▶", Btn::Quiet)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.page_by(1);
                                cx.notify();
                            }))
                            .into_any_element(),
                    )
                } else {
                    Some(crate::widgets::btn_off(t, ms, "▶", Btn::Quiet).into_any_element())
                }),
        );
        if has_narrow {
            return div()
                .flex()
                .flex_col()
                .w_full()
                .child(bar)
                .child(narrow)
                .into_any_element();
        }
        bar.into_any_element()
    }

    /// The export row. It says what it writes — the LOADED rows — because an
    /// export that silently paged the whole table would be a different feature.
    fn export_row(&self, tab: &Tab, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = self.t();
        let ms = self.scale;
        let mut row = div()
            .flex()
            .items_center()
            .gap_2()
            .w_full()
            .px_3()
            .py_1()
            .bg(t.panel())
            .border_b_1()
            .border_color(t.border())
            .child(self.small(
                format!("Export {} loaded row(s) as", tab.rows.len()),
                t.muted(),
            ));

        for f in [Format::Csv, Format::Tsv, Format::Json] {
            let on = self.export_format == f;
            row = row.child(
                chip(t, ms, format!("fmt-{}", f.label()), f.label(), on)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        // Keep the extension honest when the format changes.
                        let old = this.export_format.extension();
                        this.export_format = f;
                        let path = this.export_path.read(cx).text().to_string();
                        if path.ends_with(old) {
                            let stem = path.trim_end_matches(old).trim_end_matches('.').to_string();
                            let next = format!("{stem}.{}", f.extension());
                            this.export_path.update(cx, |i, cx| i.set_text(next, cx));
                        }
                        cx.notify();
                    })),
            );
        }

        row.child(div().w(px(ms.base() * 18.0)).child(self.field(ms.small(), self.export_path.clone())))
            // The file CHOOSER, so a path does not have to be typed. The same
            // portal the connection window's "browse…" uses.
            .child(
                btn(t, ms, "export-pick", self.tr("form.browse"), Btn::Secondary).on_click(
                    cx.listener(|this, _, _, cx| {
                        let input = this.export_path.clone();
                        crate::form::pick_new_path(
                            input,
                            |why, cx| {
                                let _ = cx;
                                eprintln!("lode: {why}");
                            },
                            cx,
                        );
                    }),
                ),
            )
            .child(
                btn(t, ms, "export-write", self.tr("export.loaded"), Btn::Primary)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.write_export(cx);
                        cx.notify();
                    })),
            )
            // ALL of it, not just what is on screen. The row has always said
            // "loaded row(s)" and been honest about it; this is the other
            // answer, and the one somebody exporting a table actually wants.
            .children((tab.total.unwrap_or(0) > tab.rows.len() || tab.has_more).then(|| {
                btn(t, ms, "export-all", self.tr("export.all"), Btn::Secondary).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.start_export_all(cx);
                        cx.notify();
                    }),
                )
            }))
            .into_any_element()
    }

    fn table_el(&self, tab: &Tab, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = self.t();
        let ms = self.scale;
        let cols: Vec<(usize, String)> = tab
            .grid_columns()
            .into_iter()
            .map(|(i, c)| (i, c.name.clone()))
            .collect();
        if cols.is_empty() {
            return div().p_3().child(self.small(self.tr("result.no_columns"), t.muted())).into_any_element();
        }
        // A statement that ran and matched nothing. It drew the headings over
        // an empty rectangle, which reads as a result still loading.
        if tab.rows.is_empty() && tab.state == RunState::Done {
            return div()
                .flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(self.empty_state("empty.rows", "empty.rows_hint"))
                .into_any_element();
        }

        let sort = tab.sort;
        let tab_id = tab.id;
        // The grid's REAL width. A scrolling container needs content wider than
        // itself or there is nothing to scroll, and the width has to be exact:
        // one pixel short and the last column is unreachable, which is the bug
        // this is fixing.
        let total_w: f32 = ms.num_w()
            + cols
                .iter()
                .map(|(ci, _)| tab.widths.get(ci).copied().unwrap_or(ms.col_w()) + 3.0)
                .sum::<f32>();
        let mut header = div()
            .flex()
            .w_full()
            .bg(t.header_bg())
            .border_b_1()
            .border_color(t.border())
            .flex_none()
            .overflow_hidden()
            .child(
                div()
                    .w(px(ms.num_w()))
                    .flex_none()
                    .px(px(ms.cell_pad()))
                    .child(self.small("#", t.header_fg())),
            );
        for (ci, name) in &cols {
            let (ci, name) = (*ci, name.clone());
            let arrow = match sort {
                Some((c, asc)) if c == ci => {
                    if asc {
                        " \u{f0de}"
                    } else {
                        " \u{f0dd}"
                    }
                }
                _ => "",
            };
            header = header.child(
                div()
                    .id(SharedString::from(format!("hdr-{tab_id}-{ci}")))
                    .w(px(tab.widths.get(&ci).copied().unwrap_or(ms.col_w())))
                    // A long column name is cut like a long value: a header that
                    // wrapped would make the header taller than the rows and
                    // every row would be drawn at the wrong offset.
                    .flex_none()
                    .overflow_hidden()
                    .cursor_pointer()
                    .hover(|d| d.bg(t.hover_mark()))
                    .child({
                        // The NAME with its type, and under it how much of the
                        // page actually has the field. A document store
                        // declares no column types, so the only honest source
                        // is the page in hand — which is why the count it is
                        // out of is shown beside the percentage and never on
                        // its own.
                        let w = tab.widths.get(&ci).copied().unwrap_or(ms.col_w());
                        let declared = tab
                            .columns
                            .get(ci)
                            .map(|c| c.type_name.clone())
                            .filter(|s| !s.trim().is_empty());
                        let sum = crate::workspace::column_summary(
                            &tab.rows,
                            ci,
                            declared.as_deref(),
                        );
                        let mut head = div().flex().flex_col().w(px(w)).overflow_hidden();
                        head = head.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .w(px(w))
                                .overflow_hidden()
                                .px(px(ms.cell_pad()))
                                .child(
                                    div()
                                        .flex_1()
                                        .truncate()
                                        .text_size(ms.small())
                                        .text_color(t.header_fg())
                                        .child(SharedString::from(name.clone())),
                                )
                                // The sort arrow, its OWN element. Glued to the
                                // end of the name it was cut off with the name:
                                // a column narrow enough to truncate lost the
                                // one mark that says how it is ordered.
                                .children((!arrow.is_empty()).then(|| {
                                    div()
                                        .flex_none()
                                        .text_size(ms.tiny())
                                        .text_color(t.accent())
                                        .child(arrow.trim())
                                }))
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(ms.tiny())
                                        .text_color(t.badge(sum.kind))
                                        .child(sum.kind),
                                ),
                        );
                        // EVERY column gets the bar, and only the ones with
                        // gaps get the number.
                        //
                        // It used to be drawn only where something was
                        // missing, on the argument that a full bar says
                        // nothing. The argument was wrong in one way that
                        // matters: a column with no bar is ambiguous — full,
                        // or a bar that failed to draw? — and ambiguity costs
                        // more than a quiet line does.
                        //
                        // So the bar is always there and the LOUDNESS carries
                        // the meaning: a full one in the divider's own grey,
                        // which is barely a line, and a partial one in the
                        // warning colour with "11 of 12" under it. The eye is
                        // still taken straight to the gaps.
                        if sum.total > 0 {
                            let full = sum.present == sum.total;
                            let frac = (sum.present as f32 / sum.total as f32).clamp(0.0, 1.0);
                            head = head
                                .child(
                                    // The bar, then the number. A bar alone is a
                                    // feeling; a number alone is read without
                                    // noticing. Both is how it is scanned.
                                    div()
                                        .flex()
                                        .w(px(w))
                                        .h(px(2.0))
                                        .flex_none()
                                        .bg(t.border())
                                        .child(
                                            div()
                                                .w(gpui::relative(frac))
                                                .h_full()
                                                // A full column is GREEN and
                                                // a gappy one is the warning
                                                // colour. The divider's grey
                                                // was too quiet to see — it
                                                // read as no bar at all,
                                                // which is the ambiguity the
                                                // bar was made to remove.
                                                .bg(if full { t.success() } else { t.warning() }),
                                        ),
                                )
                                // The NUMBER only where it says something.
                                // "12 of 12" under every column is a second
                                // row of the grid spent on nothing, and the
                                // bar above already says it.
                                .children((!full).then(|| {
                                    div()
                                        .w(px(w))
                                        .truncate()
                                        .px(px(ms.cell_pad()))
                                        .text_size(ms.tiny())
                                        .text_color(t.warning())
                                        .child(SharedString::from(format!(
                                            "{} of {}",
                                            sum.present, sum.total
                                        )))
                                }));
                        }
                        head
                    })
                    // The whole story on hover, including the percentage, which
                    // does not have to take a line of the grid to be available.
                    .tooltip({
                        let (th, sc) = (self.theme.clone(), self.scale);
                        let sum = crate::workspace::column_summary(
                            &tab.rows,
                            ci,
                            tab.columns
                                .get(ci)
                                .map(|c| c.type_name.as_str())
                                .filter(|s| !s.trim().is_empty()),
                        );
                        let words = format!(
                            "{name} — {} · {}% of {} row(s) have it",
                            sum.kind,
                            sum.percent(),
                            sum.total
                        );
                        crate::tip::Tip::build(words, None, th, sc)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.sort_by(tab_id, ci);
                        cx.notify();
                    })),
            );
            // The handle between this column and the next. It is its own strip
            // so that dragging never sorts: a click that moved is not a click.
            let start_w = tab.widths.get(&ci).copied().unwrap_or(ms.col_w());
            header = header.child(
                div()
                    .id(SharedString::from(format!("grip-{tab_id}-{ci}")))
                    .w(px(3.0))
                    .h_full()
                    // A grip is something to aim a pointer at, so it uses the
                    // visible `divider` rather than the box-edge `border`,
                    // which vanishes into the base on half the palettes.
                    .bg(t.divider())
                    .hover(|d| d.bg(t.accent()))
                    .cursor_col_resize()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                            this.resizing = Some((tab_id, ci, f32::from(ev.position.x), start_w));
                            cx.notify();
                        }),
                    ),
            );
        }

        let rows: Vec<Vec<Value>> = tab.rows.clone();
        let first = tab.from;
        let (num_fg, null_fg, row_alt, fg) = (t.row_number(), t.null_fg(), t.row_alt(), t.fg());
        let cols2 = cols.clone();
        let widths: HashMap<usize, f32> = tab.widths.clone();
        // Which columns hold NUMBERS, worked out once for the page rather than
        // per cell: a column of right-aligned numbers lines its digits up by
        // place value, which is most of what scanning a column of amounts is.
        let aligns: HashMap<usize, crate::workspace::Align> = cols
            .iter()
            .map(|(ci, _)| {
                let declared = tab
                    .columns
                    .get(*ci)
                    .map(|c| c.type_name.as_str())
                    .filter(|x| !x.trim().is_empty());
                let sum = crate::workspace::column_summary(&tab.rows, *ci, declared);
                (*ci, crate::workspace::cell_align(sum.kind))
            })
            .collect();

        let list = uniform_list(
            "rows",
            rows.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx2| {
                // Read from the workspace rather than from a captured copy: a
                // captured one is this frame's answer to last frame's question,
                // and the editor has to appear in the frame the click lands in.
                let tb = this.tabs.iter().find(|t| t.id == tab_id);
                let editing_cell = tb.and_then(|t| t.editing);
                let editable_here = tb.map_or(false, |t| {
                    this.meta(&t.driver).map_or(false, |m| m.caps.edit) && t.object.is_some()
                });
                let edit_input = this.inputs.get(&(tab_id, "edit".to_string())).cloned();
                let hover_bg = this.t().hover_mark();
                // WHICH ROW AM I ON. Read from the workspace, like the editor
                // above: the grid drew no cursor at all, so `j` and `k` moved
                // something invisible and a click on a row did nothing anybody
                // could see.
                let here = tb.and_then(|t| t.selected);
                // WHICH CELL. Only on the row the cursor is on — a column
                // highlight running down the whole grid would be a second
                // cursor competing with the first.
                let here_col = tb.map(|t| t.cursor_col).unwrap_or(0);
                let (sel_bg, accent) = (this.t().selected_mark(), this.t().accent());
                let mut out = Vec::new();
                for i in range {
                    let on = here == Some(i);
                    let mut line = div()
                        .id(SharedString::from(format!("row-{tab_id}-{i}")))
                        .flex()
                        .w_full()
                        .h(px(ms.row_h()))
                        // The same mark the rail uses for the chosen panel: a
                        // filled background AND an edge. The background alone
                        // is nearly invisible on several light palettes even
                        // after `selected_mark`; the edge is unmistakable.
                        .when(on, |d| d.bg(sel_bg).border_l_2().border_color(accent))
                        // The edge is reserved on EVERY row, in the row's own
                        // colour: without it the chosen row is two pixels wider
                        // than its neighbours and the whole grid shifts as the
                        // cursor moves.
                        .when(!on, |d| d.border_l_2().border_color(gpui::transparent_black()))
                        .on_click(cx2.listener(move |this, _, _, cx| {
                            this.select_row(tab_id, i, cx);
                        }))
                        // The right button on a row: show it, copy it three
                        // ways, edit it, delete it. Copying a row at all was
                        // possible only as part of an export.
                        .on_mouse_down(
                            MouseButton::Right,
                            cx2.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                this.select_row(tab_id, i, cx);
                                let editable = this
                                    .tabs
                                    .iter()
                                    .find(|t| t.id == tab_id)
                                    .map_or(false, |t| {
                                        this.meta(&t.driver).map_or(false, |m| m.caps.edit)
                                            && t.object.is_some()
                                    });
                                this.open_menu(
                                    crate::menu::Target::Row { tab: tab_id, row: i, editable },
                                    ev.position,
                                    cx,
                                );
                            }),
                        )
                        // ONE ROW TALL, whatever is in it. `uniform_list` puts
                        // every row at a fixed offset, so a cell that grows
                        // taller than its row does not push the next one down —
                        // it paints OVER it. A MongoDB document with a nested
                        // array in a column turned rows two to twelve into one
                        // unreadable stack, and the last row poured a column of
                        // text hundreds of pixels into the empty space below.
                        .flex_none()
                        .overflow_hidden()
                        // Alternating rows: the stripe is a surface from the
                        // theme, not a computed shade.
                        .when(i % 2 == 1, |d| d.bg(row_alt))
                        .child(
                            div()
                                .w(px(ms.num_w()))
                                .flex_none()
                                .truncate()
                                .px(px(ms.cell_pad()))
                                .text_size(ms.tiny())
                                .text_color(num_fg)
                                .child(SharedString::from((first + i + 1).to_string())),
                        );
                    for (at, (ci, _)) in cols2.iter().enumerate() {
                        let on_cell = on && at == here_col;
                        let cell = rows.get(i).and_then(|r| r.get(*ci));
                        let (text, colour, is_null) = match cell.and_then(cell_text) {
                            None => ("NULL".to_string(), null_fg, true),
                            Some(s) => (s.replace('\n', "⏎"), fg, false),
                        };
                        let right = aligns.get(ci).copied()
                            == Some(crate::workspace::Align::Right);
                        let w = widths.get(ci).copied().unwrap_or(ms.col_w());
                        // A key column is not editable — changing it would move
                        // the row rather than change it — and neither is a
                        // column the engine never mentioned.
                        let col_editable =
                            tb.map_or(false, |t| crate::workspace::column_editable(t, *ci));
                        // The GRID had no way to edit at all. Editing existed in
                        // the detail panel only, which is not where somebody
                        // looks for it — "there is no editing in table" was
                        // exactly right.
                        if editable_here && editing_cell == Some((i, *ci)) {
                            if let Some(input) = edit_input.clone() {
                                line = line
                                    .child(
                                        div()
                                            .w(px(w))
                                            .flex_none()
                                            .overflow_hidden()
                                            .px(px(ms.cell_pad()))
                                            .text_size(ms.body())
                                            .child(input),
                                    )
                                    .child(div().w(px(3.0)).flex_none());
                                continue;
                            }
                        }
                        line = line
                            .child(
                                // ONE LINE, cut at the column's edge with an
                                // ellipsis. A grid is for scanning; the whole
                                // value is read in the detail panel and in the
                                // JSON view, which exist for exactly that.
                                // Making a row as tall as its tallest cell
                                // would mean measuring every row before laying
                                // out any, which is what `uniform_list` exists
                                // not to do — and it would buy a worse grid.
                                // A block inside the flex slot, both with the
                                // same real width. A flex ITEM is measured by
                                // the flex algorithm before its own width is
                                // settled, and GPUI draws the ellipsis only
                                // against a width known at measure time — so
                                // the slot alone cut the text off mid-glyph
                                // with no `…` to say it had.
                                div()
                                    .id(SharedString::from(format!("cell-{tab_id}-{i}-{ci}")))
                                    .w(px(w))
                                    .flex_none()
                                    .overflow_hidden()
                                    // Visibly editable: the pointer changes and
                                    // the cell lights, so the gesture is
                                    // discoverable instead of being something to
                                    // be told about.
                                    .when(editable_here && col_editable, |d| {
                                        d.cursor_pointer().hover(move |h| h.bg(hover_bg))
                                    })
                                    // The cell under the cursor is OUTLINED,
                                    // not filled: the row it is on is already
                                    // filled, and a second fill on top of it
                                    // reads as a different kind of selection.
                                    .when(on_cell, |d| d.border_1().border_color(accent))
                                    .child(
                                        div()
                                            .w(px(w))
                                            .truncate()
                                            .px(px(ms.cell_pad()))
                                            .text_size(ms.body())
                                            .text_color(colour)
                                            .when(right, |d| d.text_right())
                                            // NULL is not a value called NULL.
                                            // Italic says it is the absence of
                                            // one, so a cell holding the four
                                            // letters as TEXT can still be told
                                            // apart from an empty one.
                                            .when(is_null, |d| d.italic())
                                            .child(SharedString::from(text)),
                                    )
                                    .on_click(cx2.listener({
                                        let ci = *ci;
                                        move |this, _, _, cx| {
                                            this.click_cell(tab_id, i, ci, cx);
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(div().w(px(3.0)).flex_none());
                    }
                    out.push(line);
                }
                out
            }),
        )
        .track_scroll(self.grid_rows.clone())
        .h_full();

        // Header and rows share ONE horizontally scrolling parent, so the
        // headings move with their columns for free. Headings that stay put
        // while the data slides under them are worse than no headings: every
        // value would be read under the wrong name.
        //
        // The row-number column is NOT pinned. Pinning it means a second column
        // outside the scroller, which means a second virtualised list, which
        // means two lists sharing one vertical scroll position — real work for
        // a small gain, and this grid already numbers its rows in order. Said
        // here rather than left to be wondered about.
        let body = div()
            .id("grid-h")
            .flex_1()
            .overflow_x_scroll()
            .track_scroll(&self.grid_scroll)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(total_w))
                    .h_full()
                    // IT MUST NOT SHRINK. The scroller is a flex row and this
                    // is its item, so `w(total_w)` is a size taffy is free to
                    // take back — and it does, down to the container's width,
                    // which leaves nothing overflowing and therefore nothing
                    // to scroll. gpui then clamps every offset to its own
                    // `scroll_max` of zero, so the wheel and the bar both go
                    // dead while the columns past the edge stay clipped and
                    // unreachable.
                    //
                    // The same rule as `widgets::scroll`, on the other axis: a
                    // flex item shrinks before its container scrolls.
                    .flex_none()
                    .child(header)
                    .child(div().flex_1().child(list)),
            )
            // Three ways, because people try them in this order and conclude
            // from the FIRST one that there is no horizontal scrolling at all.
            //
            //   1. A horizontal delta of its own — two fingers on a trackpad, a
            //      mouse wheel that tilts. This is what gets tried first and it
            //      was the one being thrown away: the handler returned unless
            //      shift was held, so the most natural gesture did nothing.
            //   2. Shift and the wheel, for a mouse with one wheel.
            //   3. The bar below, which now drags.
            //
            // A plain vertical wheel is left alone so it still scrolls rows.
            .on_scroll_wheel(cx.listener(move |this, ev: &gpui::ScrollWheelEvent, _, cx| {
                let d = ev.delta.pixel_delta(px(ms.row_h()));
                let (dx, dy) = (f32::from(d.x), f32::from(d.y));
                if dx.abs() > 0.0 {
                    this.scroll_grid(-dx);
                    cx.notify();
                    return;
                }
                if ev.modifiers.shift && dy.abs() > 0.0 {
                    this.scroll_grid(dy);
                    cx.notify();
                }
            }));

        // The ROWS scroll vertically too, and said nothing about it either.
        // `uniform_list` keeps its own handle, and that handle is the one the
        // bar has to be measured from: the list's viewport is what is shown
        // and the list's content is what there is.
        let rows_handle = self.grid_rows.0.borrow().base_handle.clone();
        let mut out = div()
            .flex()
            .flex_col()
            .size_full()
            .child(self.scrolled_y(&rows_handle, "grid-rows", body.into_any_element(), cx));
        // A visible bar. GPUI draws none for a scrolling div, and a grid that
        // scrolls with no sign that it scrolls is a grid whose extra columns
        // are still invisible — which was the whole complaint.
        // The MEASURED width of the scroller, not a width derived from the
        // window. The derivation subtracts the rail, the panel and a padding,
        // and every one of those is a chance to be wrong by a few pixels — and
        // being wrong HIGH gives a thumb that is nearly full while the last
        // columns cannot be reached, which is one fault wearing two faces.
        //
        // `bounds()` is only filled once the element has been painted, so the
        // first frame falls back to the derivation and every frame after uses
        // the truth.
        let measured = f32::from(self.grid_scroll.bounds().size.width);
        let shown = if measured > 1.0 { measured } else { self.canvas_w.max(1.0) };
        let bar = crate::workspace::hbar(
            total_w,
            shown,
            f32::from(self.grid_scroll.offset().x),
        );
        self.grid_overflow.set(bar.map(|b| b.max).unwrap_or(0.0));
        if let Some(b) = bar {
            let (frac, at) = (b.frac, b.at);
            // A flex row with a spacer, not an absolutely positioned thumb.
            // The absolute version drew nothing: a percentage width inside a
            // six-pixel absolutely positioned box is the kind of thing that
            // resolves to zero without complaining, and a scrollbar that is
            // invisible is the bug it was added to fix.
            let dragging = self.hbar_drag.get();
            out = out.child(
                div()
                    .id("grid-hbar")
                    .flex()
                    .w_full()
                    // Thicker than the six pixels it was: a bar has to be
                    // grabbable, and a seven-pixel target is a target people
                    // miss. Derived, so it stays grabbable at every text size.
                    .h(px(ms.hbar_h() * 2.0))
                    .flex_none()
                    .bg(t.status())
                    .cursor_pointer()
                    .child(div().w(gpui::relative(at)).h_full())
                    .child(
                        div()
                            .w(gpui::relative(frac))
                            .h_full()
                            // The thumb says it is being dragged. Both arms of
                            // this were the accent, so a drag looked exactly
                            // like a hover and the bar gave no feedback at all.
                            .bg(if dragging { t.fg() } else { t.accent() }),
                    )
                    // Pressing anywhere on the track jumps there, which is what
                    // a click on a scrollbar's empty half should do anyway.
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                            this.hbar_drag.set(true);
                            this.drag_hbar_to(f32::from(ev.position.x), total_w);
                            cx.notify();
                        }),
                    ),
            );
        }
        // The move and the release are on the WHOLE result area, not on the bar:
        // a drag that stopped the moment the pointer left a twelve-pixel strip
        // would be a drag nobody could finish.
        let out = out
            .on_mouse_move(cx.listener(move |this, ev: &gpui::MouseMoveEvent, _, cx| {
                if this.hbar_drag.get() {
                    this.drag_hbar_to(f32::from(ev.position.x), total_w);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|this, _: &gpui::MouseUpEvent, _, cx| {
                    if this.hbar_drag.replace(false) {
                        cx.notify();
                    }
                }),
            );
        out.into_any_element()
    }

    /// Where the result area starts, in window coordinates.
    ///
    /// The rail plus the panel plus the left padding — the same subtraction the
    /// layout performs, so the two cannot disagree about anything but a resize
    /// in flight. It had been left at `base * 3.1`, the rail's width BEFORE the
    /// rail got its own size, so every figure derived from it was out by
    /// twenty-odd pixels: the grid thought it was wider than it was and the
    /// scrollbar thought there was less to scroll.
    fn grid_left(&self) -> f32 {
        self.scale.rail_w() + self.scale.panel_w() + 8.0
    }

    /// Put the grid where a pointer at `x` says, treating the bar as a map of
    /// the whole width.
    fn drag_hbar_to(&self, x: f32, total_w: f32) {
        // The same measured width and the same left edge the BAR was drawn
        // from. Drawing from one number and dragging from another is how a
        // thumb ends up not following the pointer.
        let b = self.grid_scroll.bounds();
        let measured = f32::from(b.size.width);
        let shown = if measured > 1.0 { measured } else { self.canvas_w.max(1.0) };
        let left = if measured > 1.0 { f32::from(b.origin.x) } else { self.grid_left() };
        let next = crate::workspace::hbar_offset(
            x,
            left,
            shown,
            total_w,
            self.grid_overflow.get(),
        );
        self.grid_scroll
            .set_offset(gpui::point(px(next), self.grid_scroll.offset().y));
    }

    /// The content, a VISIBLE vertical bar beside it, and the dragging of it.
    ///
    /// gpui draws no scrollbar for a scrolling div, so every scroller in this
    /// client was a box that moved under the wheel and said nothing about
    /// where in the content it was — or that there was any more of it. The
    /// grid grew a bar of its own for exactly that complaint, sideways; this
    /// is the same answer for the other axis, written once so the next
    /// scroller gets it for free.
    ///
    /// Every number is MEASURED from the handle (`bounds` and `max_offset`,
    /// both filled during paint), never derived from the window: a derived
    /// height is a subtraction of guesses, and being wrong HIGH gives a thumb
    /// that looks full while the last rows cannot be reached.
    fn scrolled_y(
        &self,
        handle: &gpui::ScrollHandle,
        id: &'static str,
        inner: gpui::AnyElement,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (t, ms) = (self.t(), self.scale);
        let shown = f32::from(handle.bounds().size.height);
        let top = f32::from(handle.bounds().origin.y);
        let max = f32::from(handle.max_offset().height);
        let total = shown + max;
        // The arithmetic has no axis: `hbar` is given a total, what is shown
        // and where it is, and answers with a thumb.
        let bar = crate::workspace::hbar(total, shown, f32::from(handle.offset().y));
        // The content is held in a COLUMN of its own, and the scroller in it
        // is the column's one item. Handed straight to the row instead, the
        // scroller is a row item whose height is its content — all hundred
        // rows of it — so it grows past the pane and scrolls nothing, which
        // is the same fault one axis over that this area has had twice.
        let group = SharedString::from(format!("{id}-scroller"));
        let row = div()
            .group(group.clone())
            // What the bar is positioned against. It lies OVER the content,
            // so a column of rows is not narrowed by three pixels of
            // furniture that is only wanted while somebody is scrolling.
            .relative()
            .flex()
            .size_full()
            .min_h_0()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .child(inner),
            );
        let Some(b) = bar else {
            return row.into_any_element();
        };
        let (frac, at) = (b.frac, b.at);
        let dragging = self.vbar_drag.get();
        // THIN AND SEE-THROUGH. A bar is furniture: it says where in the
        // content this is, and the content is what somebody came to read. So
        // it is the accent at a third of its weight, thickening under the
        // pointer and again while it is being dragged — and there is no
        // track behind it at all.
        let thumb = Rgba {
            a: if dragging { 0.85 } else { 0.35 },
            ..t.accent()
        };
        let row = row.child(
            div()
                .id(SharedString::from(format!("{id}-vbar")))
                .absolute()
                .top_0()
                .right_0()
                .h_full()
                .w(px(ms.hbar_h()))
                .flex()
                .flex_col()
                .cursor_pointer()
                // SHOWN WHILE THE POINTER IS HERE. A bar answers "where am I
                // and is there more", which is a question people have while
                // they are reading this box and not while they are reading
                // another one. The bar is inside the group it reacts to, so
                // moving onto it to drag it does not lose the hover — the
                // mistake the tree's own links made.
                .when(!dragging, |d| {
                    d.invisible().group_hover(group.clone(), |d| d.visible())
                })
                .child(div().h(gpui::relative(at)).w_full())
                .child(div().h(gpui::relative(frac)).w_full().bg(thumb))
                // Pressing anywhere on the track jumps there, which is what a
                // press on a scrollbar's empty half should do anyway.
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener({
                        let h = handle.clone();
                        move |this, ev: &gpui::MouseDownEvent, _, cx| {
                            this.vbar_drag.set(true);
                            jump_y(&h, f32::from(ev.position.y), top, shown, total, max);
                            cx.notify();
                        }
                    }),
                ),
        );
        // The move and the release are on the WHOLE view, not on the bar: a
        // drag that stopped the moment the pointer left a six-pixel strip
        // would be a drag nobody could finish.
        row.on_mouse_move(cx.listener({
            let h = handle.clone();
            move |this, ev: &gpui::MouseMoveEvent, _, cx| {
                if this.vbar_drag.get() {
                    jump_y(&h, f32::from(ev.position.y), top, shown, total, max);
                    cx.notify();
                }
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|this, _: &gpui::MouseUpEvent, _, cx| {
                if this.vbar_drag.replace(false) {
                    cx.notify();
                }
            }),
        )
        .into_any_element()
    }

    /// Move the TAB STRIP sideways by `dx` pixels, clamped to what there is.
    ///
    /// Written out rather than left to gpui's own wheel handling, which maps a
    /// vertical wheel onto a sideways scroller only when nothing else about
    /// the element scrolls — a condition nobody can see and which changes
    /// under you. The arrows at the ends of the strip call this too, so there
    /// is one answer to "move the tabs" and the arrows cannot disagree with
    /// the wheel.
    fn scroll_tabs(&self, dx: f32) {
        let max = f32::from(self.tab_scroll.max_offset().width);
        let now = f32::from(self.tab_scroll.offset().x);
        let next = crate::workspace::clamped_scroll(now, dx, max);
        self.tab_scroll
            .set_offset(gpui::point(px(next), self.tab_scroll.offset().y));
    }

    /// Move the grid sideways by `dx` pixels, clamped to what there is.
    ///
    /// One handle on the workspace rather than one per tab: only one grid is
    /// being looked at, and a per-tab handle would be state that outlives the
    /// thing it describes.
    fn scroll_grid(&self, dx: f32) {
        // The derived overflow, not the handle's — see `grid_overflow`.
        let max = self.grid_overflow.get();
        let now = f32::from(self.grid_scroll.offset().x);
        let next = clamped_scroll(now, dx, max);
        self.grid_scroll
            .set_offset(gpui::point(px(next), self.grid_scroll.offset().y));
    }

    /// The document view: one expandable record per row, with a type badge on
    /// every field. This is what a document store should open in, and what the
    /// previous client could not show at all.
    fn tree_el(&self, tab: &Tab, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = self.t();
        let ms = self.scale;
        // The same question the JSON view asks, answered the same way: the
        // ENGINE says whether this result can be written to, and a result
        // that is not a table of some object cannot be.
        let can_write =
            self.meta(&tab.driver).map_or(false, |m| m.caps.edit) && tab.object.is_some();
        // IT SCROLLS. It was `overflow_hidden`, which CLIPS: every record
        // past the height of the pane was drawn and then thrown away, so a
        // result with twenty records showed the first few and nothing could
        // reach the rest. The JSON view beside it has scrolled all along,
        // which is why this looked like a tree with no records rather than a
        // tree with no scrollbar.
        // Through the HELPER, not by hand. It was `overflow_hidden`, which
        // CLIPS: every record past the height of the pane was drawn and then
        // thrown away, so a result with twenty records showed the first few
        // and nothing could reach the rest. Adding `overflow_y_scroll` to the
        // same column would have swapped that for the other fault the helper
        // exists to prevent — a flex item shrinks before its container
        // scrolls, so the records would have been squeezed into the pane
        // instead. The rows go in an inner column that sizes to its content.
        let mut out = crate::widgets::scroll("tree-view")
            .outer(|d| d.track_scroll(&self.tree_scroll));
        // Everything on screen, in one go — the answer to "I want this
        // somewhere else" when the something else is the whole result.
        if !tab.rows.is_empty() {
            let docs: Vec<Value> = (0..tab.rows.len().min(200)).map(|i| tab.document(i)).collect();
            let all = serde_json::to_string_pretty(&docs).unwrap_or_else(|_| "[]".into());
            out = out.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .child(self.small(format!("{} document(s)", tab.rows.len()), t.muted()))
                    .child(
                        btn(t, ms, "tree-copy-all", self.tr("ui.copy_all"), Btn::Link)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(all.clone()));
                                this.toast(this.tr("toast.copied").to_string(), false);
                                cx.notify();
                            })),
                    ),
            );
        }
        for i in 0..tab.rows.len().min(200) {
            let doc = tab.document(i);
            let open = tab.expanded.contains(&i);
            let tab_id = tab.id;
            out = out.child(
                div()
                    .id(SharedString::from(format!("doc-{tab_id}-{i}")))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py(px(2.0))
                    .cursor_pointer()
                    .hover(|d| d.bg(t.hover_mark()))
                    .child(self.small(format!("{}", i + 1), t.row_number()))
                    .child(self.small(if open { "\u{f0d7}" } else { "\u{f0da}" }, t.muted()))
                    // THE PREVIEW TAKES WHAT IS LEFT, and the links after it
                    // sit against the right edge.
                    //
                    // It used to be given a width worked out by subtracting
                    // guesses — the number, the arrow, the gaps, the word
                    // "copy" — from the canvas. Every guess was a number
                    // nobody could check, and the first one was wrong by
                    // exactly half a word. `flex_1` with `min_w_0` is the
                    // same statement made to the layout instead of to
                    // arithmetic: take the slack, shrink before the row
                    // overflows, put the ellipsis where the text actually
                    // runs out.
                    //
                    // `min_w_0` for the reason it is needed everywhere in
                    // this file: without it a flex item's minimum is its
                    // content, and the preview would push the links off the
                    // edge rather than give way.
                    .child(
                        div()
                            .id(SharedString::from(format!("dp-{tab_id}-{i}")))
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .truncate()
                            .text_size(ms.small())
                            .text_color(t.fg())
                            .tooltip(crate::tip::Tip::build(
                                crate::workspace::doc_preview(&doc, 400),
                                None,
                                self.theme.clone(),
                                self.scale,
                            ))
                            .child(SharedString::from(crate::workspace::doc_preview(&doc, 400))),
                    )
                    // THE WHOLE DOCUMENT, from the tree. A field in the tree
                    // is already editable by clicking it; this is the other
                    // half of the same offer, so the view somebody reads in
                    // never decides what they are allowed to change.
                    // ICONS, not three sentences. "Edit the whole row" and
                    // "copy" at the end of every record was a column of words
                    // as wide as the words, repeated down the view — and a
                    // third one for removing a row would have made it wider
                    // still. A glyph each, with the sentence on hover.
                    .children(can_write.then(|| {
                        self.row_action(
                            format!("dedit-{tab_id}-{i}"),
                            "\u{f044}",
                            "ui.edit_row",
                            t.muted(),
                            cx.listener(move |this, _, _, cx| {
                                this.begin_doc_edit(tab_id, i, true, cx);
                            }),
                        )
                    }))
                    .child(self.row_action(
                        format!("dcopy-{tab_id}-{i}"),
                        "\u{f0c5}",
                        "ui.copy",
                        t.muted(),
                        cx.listener({
                            let text =
                                serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".into());
                            move |this, _, _, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.clone()));
                                this.toast(this.tr("toast.copied").to_string(), false);
                                cx.notify();
                            }
                        }),
                    ))
                    // REMOVING ONE, where the engine says a row can be
                    // written at all. It goes through the same door as the
                    // menu's: the statement is proposed and shown, and
                    // nothing is removed until it is confirmed.
                    .children(can_write.then(|| {
                        self.row_action(
                            format!("ddel-{tab_id}-{i}"),
                            "\u{f1f8}",
                            "menu.delete_row",
                            t.error(),
                            cx.listener(move |this, _, _, cx| {
                                this.propose_write(tab_id, i, Vec::new(), true, cx);
                                cx.notify();
                            }),
                        )
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(tb) = this.tabs.iter_mut().find(|t| t.id == tab_id) {
                            if !tb.expanded.remove(&i) {
                                tb.expanded.insert(i);
                            }
                        }
                        cx.notify();
                    })),
            );
            if open {
                out = out.child(self.tree_level(self.value_el(&doc, tab, 1, Some(i), cx)));
            }
        }
        self.scrolled_y(&self.tree_scroll.clone(), "tree", out.into_any_element(), cx)
    }

    /// The in-place editor: the field, a tick and a cross.
    ///
    /// One definition, used wherever a value is edited. The tree edits through
    /// exactly this, so a document's field and a table's cell take the same
    /// road out — `commit_edit`, `propose_write`, the engine's `row.write`, the
    /// same classification, the same confirmation and the same audit row. There
    /// is no second, softer path, which is the only way the promise about
    /// writing means anything.
    /// The card that edits one cell.
    ///
    /// Under the grid and across the pane, because that is where there is
    /// room: the cell it belongs to is one line tall and as wide as its
    /// column, and a box that size cannot show a sentence, let alone let
    /// somebody correct one. It says WHICH cell, so a card that wide is not
    /// ambiguous about what it will write.
    fn cell_card(&self, tab: &Tab, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let (t, ms) = (self.t(), self.scale);
        let (row, col) = tab.editing?;
        let (_, ed) = self.cell_editor.as_ref().filter(|(id, _)| *id == tab.id)?;
        let name = tab.columns.get(col).map(|c| c.name.clone()).unwrap_or_default();
        let tab_id = tab.id;
        Some(
            div()
                .flex()
                .flex_col()
                .w_full()
                .flex_none()
                .gap_1()
                .px_3()
                .py_2()
                .bg(t.panel())
                .border_t_1()
                .border_color(t.accent())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(self.small(
                            format!("{name} \u{b7} {} {}", self.lang.tr("result.row"), row + 1),
                            t.title(),
                        ))
                        .child(div().flex_1())
                        .child(self.small(self.tr("edit.keys"), t.muted())),
                )
                .child(div().w_full().text_size(ms.body()).child(ed.clone()))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            btn(t, ms, "cell-save", self.tr("ui.save"), Btn::Primary).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.commit_edit(tab_id, cx);
                                    cx.notify();
                                }),
                            ),
                        )
                        .child(
                            btn(t, ms, "cell-cancel", self.tr("ui.cancel"), Btn::Quiet).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    if let Some(tb) =
                                        this.tabs.iter_mut().find(|x| x.id == tab_id)
                                    {
                                        tb.editing = None;
                                    }
                                    this.cell_editor = None;
                                    cx.notify();
                                }),
                            ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// The card that edits a WHOLE row, as JSON.
    ///
    /// The same place as the cell card and for the same reason: there is no
    /// room for a document inside the row it came from. It is drawn in every
    /// view — the tree, the table and the JSON — because which view somebody
    /// is reading in has nothing to do with whether they want to change what
    /// they are reading.
    fn doc_card(&self, tab: &Tab, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.doc_whole {
            return None;
        }
        let (t, ms) = (self.t(), self.scale);
        let row = tab.editing_doc?;
        let (_, ed) = self.doc_editor.as_ref().filter(|(id, _)| *id == tab.id)?;
        let tab_id = tab.id;
        Some(
            div()
                .flex()
                .flex_col()
                .w_full()
                .flex_none()
                .gap_1()
                .px_3()
                .py_2()
                .bg(t.panel())
                .border_t_1()
                .border_color(t.accent())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(self.small(
                            format!("{} {}", self.lang.tr("result.row"), row + 1),
                            t.title(),
                        ))
                        .child(div().flex_1())
                        .child(self.small(self.tr("edit.keys"), t.muted())),
                )
                // Tall enough to hold a document and no taller: the editor
                // scrolls past what fits, and a card that took the whole pane
                // would hide the row it is about.
                .child(
                    div()
                        .w_full()
                        .max_h(ms.line_h() * 16.0)
                        .overflow_hidden()
                        .text_size(ms.body())
                        .child(ed.clone()),
                )
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            btn(t, ms, "doc-save", self.tr("ui.save"), Btn::Primary).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.commit_doc_json(tab_id, cx);
                                    cx.notify();
                                }),
                            ),
                        )
                        .child(
                            btn(t, ms, "doc-cancel", self.tr("ui.cancel"), Btn::Quiet).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.leave_doc_edit(tab_id, cx);
                                }),
                            ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// THE NEW ROW, as a form of the object's own columns.
    ///
    /// In the same place as the cell card and the document card — under
    /// whichever view is showing — because adding a row is not something any
    /// one view owns, and because the thing it is about is the object rather
    /// than a row of it.
    ///
    /// Why a form and not an INSERT in the editor: everything that makes a row
    /// edit safe is on this path and none of it is on that one. The engine
    /// builds the statement in the dialect, binds every value, shows it before
    /// it runs it, asks, and files it in the audit log. Typing the INSERT by
    /// hand gets none of that, and a value with a quote in it gets a syntax
    /// error instead of a stored value.
    fn insert_card(&self, tab: &Tab, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !tab.inserting {
            return None;
        }
        let (t, ms) = (self.t(), self.scale);
        let tab_id = tab.id;
        let what = tab.object.as_ref().map(|(n, _)| n.clone()).unwrap_or_default();
        // EIGHT BOXES' WORTH, and the rest scrolls. A table of forty columns
        // would otherwise take the whole window and push the result it is
        // about off the bottom of it.
        let shown = tab.meta_columns.len().min(8) as f32;
        let box_h = (ms.control_h() + f32::from(ms.line_h())) * shown;
        let mut fields = crate::widgets::scroll(SharedString::from(format!("newrow-{tab_id}")))
            .outer(|d| {
                d.w_full()
                    .h(px(box_h))
                    .flex_none()
                    // AND the basis: the helper sets `flex_1`, which sets a
                    // flex-basis of zero, and a height with no basis behind it
                    // comes out as nothing. See the drawer.
                    .flex_basis(px(box_h))
            })
            .rows(|d| d.gap_1().px_1());
        for col in &tab.meta_columns {
            let Some(input) = self.inputs.get(&(tab_id, format!("new-{}", col.name))) else {
                continue;
            };
            fields = fields.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(ms.label_w()))
                            .flex_none()
                            .child(self.small(
                                // The key columns marked with the SAME key the
                                // tree marks them with: they are the ones a
                                // server will refuse the row over, and also the
                                // ones it may fill in itself — which is why
                                // they are marked rather than required.
                                if col.primary {
                                    format!(
                                        "{} {}",
                                        col.name,
                                        crate::workspace::field_glyph("", true)
                                    )
                                } else {
                                    col.name.clone()
                                },
                                if col.primary { t.accent() } else { t.fg() },
                            )),
                    )
                    // `min_w_0`, or a box holding a long value refuses to
                    // shrink and the row runs off the card.
                    .child(div().flex_1().min_w_0().child(self.field(ms.small(), input.clone()))),
            );
        }
        Some(
            div()
                .flex()
                .flex_col()
                .w_full()
                .flex_none()
                .gap_1()
                .px_3()
                .py_2()
                .bg(t.panel())
                .border_t_1()
                .border_color(t.accent())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(self.small(
                            format!("{} \u{2014} {what}", self.tr("result.new_row")),
                            t.title(),
                        ))
                        .child(div().flex_1())
                        .child(self.small(self.tr("insert.blank_default"), t.muted())),
                )
                .child(fields)
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            btn(t, ms, "new-row-save", self.tr("ui.save"), Btn::Primary).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.propose_insert(tab_id, cx);
                                    cx.notify();
                                }),
                            ),
                        )
                        .child(
                            btn(t, ms, "new-row-cancel", self.tr("ui.cancel"), Btn::Quiet)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.leave_insert(tab_id, cx);
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    fn editor_el(&self, tab_id: u64, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (t, ms) = (self.t(), self.scale);
        let Some(input) = self.inputs.get(&(tab_id, "edit".to_string())) else {
            return div().into_any_element();
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().flex_1().child(self.field(ms.small(), input.clone())))
            .child(
                btn(t, ms, "edit-ok", "\u{f00c}", Btn::Link)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.commit_edit(tab_id, cx);
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("edit-no")
                    .tooltip(self.tip("tip.cancel_edit", Some("esc")))
                    .px_1()
                    .cursor_pointer()
                    .text_size(ms.small())
                    .text_color(t.muted())
                    .child("\u{f00d}")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(tb) = this.tabs.iter_mut().find(|x| x.id == tab_id) {
                            tb.editing = None;
                        }
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    /// ONE LEVEL of the document tree: the rows, indented, with a line down
    /// the side of them.
    ///
    /// The indent was a fixed step and the line was not drawn at all, so a
    /// level was told apart from the one above it by counting pixels. A line
    /// is followed instead of counted, which is the whole of why trees have
    /// them — and it is the same rail the Fields and Indexes tree already
    /// stands on, so the two read alike.
    ///
    /// The step is `json_indent` spaces, so the setting that says four means
    /// four here as well as in the JSON.
    fn tree_level(&self, child: gpui::AnyElement) -> gpui::Div {
        let (t, ms) = (self.t(), self.scale);
        let gap = ms.gutter();
        let step = ms.indent_by(self.json_indent);
        div()
            .flex()
            .flex_col()
            // The rail stands one gutter in, and the rows start one gutter
            // after it, so the text lands where the old padding put it.
            .ml(px((step - gap).max(0.0)))
            .pl(px(gap))
            .border_l_1()
            .border_color(t.divider())
            .child(child)
    }

    /// One value inside a document, with its type beside it.
    fn value_el(
        &self,
        v: &Value,
        tab: &Tab,
        depth: usize,
        // Which result ROW this document is, when it is one. Without it a field
        // cannot be addressed and so cannot be written.
        row: Option<usize>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let t = self.t();
        let ms = self.scale;
        let mut out = div().flex().flex_col();
        let tab_id_for_edit = tab.id;
        match v {
            Value::Object(m) => {
                for (k, val) in m {
                    let declared = tab
                        .columns
                        .iter()
                        .find(|c| &c.name == k)
                        .map(|c| c.type_name.as_str());
                    let badge = type_badge(val, declared);
                    let fgroup = SharedString::from(format!("tf-{}-{k}", tab.id));
                    out = out.child(
                        div()
                            .group(fgroup.clone())
                            .flex()
                            .items_center()
                            .gap_2()
                            // The LEVEL carries the indent now, not the row:
                            // see `tree_level`.
                            .pl(px(ms.marker_w()))
                            .py(px(1.0))
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(ms.small())
                                    .text_color(t.muted())
                                    .child(SharedString::from(k.clone())),
                            )
                            // BEFORE the value, not after it. On the right it
                            // was the last thing in the row and the first thing
                            // the edge cut off, so the one word saying what the
                            // value IS was the one word that went missing.
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(ms.tiny())
                                    .text_color(t.badge(badge))
                                    .child(SharedString::from(badge)),
                            )
                            .child({
                                // A TOP-LEVEL field of a document that is a
                                // result row can be written, so it is editable
                                // here exactly as a cell is in the grid.
                                let col = tab.columns.iter().position(|c| &c.name == k);
                                // A field whose value is an OBJECT or an ARRAY
                                // is not offered: `row.write` sets one value,
                                // and what the box would be filled with is a
                                // blob of JSON that nobody can sensibly retype.
                                // Shown and not clickable, like a nested field —
                                // an editor that opens on something it cannot
                                // write is worse than no editor.
                                let scalar = !matches!(val, Value::Object(_) | Value::Array(_));
                                let col = if scalar { col } else { None };
                                match (row, col) {
                                    // MARKED, not replaced. The value is
                                    // edited in the card below, and a cell
                                    // that turned into a box would hide the
                                    // very thing being changed.
                                    (Some(r), Some(ci)) if tab.editing == Some((r, ci)) => div()
                                        .flex_1()
                                        .px_1()
                                        .bg(t.selected_mark())
                                        .border_1()
                                        .border_color(t.accent())
                                        .text_size(ms.small())
                                        .text_color(t.fg())
                                        .child(SharedString::from(preview(val)))
                                        .into_any_element(),
                                    (Some(r), Some(ci)) => div()
                                        .id(SharedString::from(format!("tv-{}-{r}-{ci}", tab.id)))
                                        .flex_1()
                                        .cursor_pointer()
                                        .hover(|d| d.bg(t.hover_mark()))
                                        .text_size(ms.small())
                                        .text_color(t.fg())
                                        .child(SharedString::from(preview(val)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let id = this
                                                .tabs
                                                .iter()
                                                .find(|x| x.id == tab_id_for_edit)
                                                .map(|x| x.id);
                                            if let Some(id) = id {
                                                this.begin_edit(id, r, ci, cx);
                                            }
                                            cx.notify();
                                        }))
                                        .into_any_element(),
                                    _ => div()
                                        .flex_1()
                                        .text_size(ms.small())
                                        .text_color(t.fg())
                                        .child(SharedString::from(preview(val)))
                                        .into_any_element(),
                                }
                            })
                            // A value that can be seen and not taken is half
                            // useless, and GPUI has no selectable text. UNDER
                            // THE POINTER, though: a document of forty fields
                            // had forty "copy" links down its right-hand side,
                            // and the column of them was read before the data.
                            .child({
                                let raw = match val {
                                    Value::String(s) => s.clone(),
                                    other => serde_json::to_string_pretty(other)
                                        .unwrap_or_else(|_| other.to_string()),
                                };
                                div()
                                    .id(SharedString::from(format!(
                                        "fcopy-{}-{}-{k}",
                                        tab_id_for_edit,
                                        row.unwrap_or(0)
                                    )))
                                    .flex_none()
                                    .px_1()
                                    .invisible()
                                    .group_hover(fgroup.clone(), |d| d.visible())
                                    .cursor_pointer()
                                    .hover(|d| d.bg(t.hover_mark()))
                                    .text_size(ms.tiny())
                                    .text_color(t.muted())
                                    .child(self.tr("ui.copy"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                            raw.clone(),
                                        ));
                                        this.toast(this.tr("toast.copied").to_string(), false);
                                        cx.notify();
                                    }))
                            }),
                    );
                    // Not while this field is being edited: the expansion
                    // under an open editor is what made the two read as one
                    // smear of text.
                    let editing_this = row
                        .zip(tab.columns.iter().position(|c| &c.name == k))
                        .map_or(false, |(r, ci)| tab.editing == Some((r, ci)));
                    if matches!(val, Value::Object(_)) && depth < 4 && !editing_this {
                        // A nested object's fields are NOT offered for editing:
                        // `row.write` sets a top-level field, and pretending to
                        // write `a.b.c` by sending `c` would write the wrong
                        // thing. Shown, not editable, is the honest pairing.
                        out = out
                            .child(self.tree_level(self.value_el(val, tab, depth + 1, None, cx)));
                    }
                }
            }
            other => {
                out = out.child(
                    div()
                        .pl(px(ms.marker_w()))
                        .text_size(ms.small())
                        .text_color(t.fg())
                        .child(SharedString::from(preview(other))),
                );
            }
        }
        out.into_any_element()
    }

    /// JSON, coloured by what each run IS — see `workspace::json_runs`.
    ///
    /// `StyledText` with one run per piece rather than a `div` per token: a
    /// forty-field document is a few hundred tokens, and that many elements per
    /// document per frame is a layout pass nobody is paying for. The runs are
    /// byte lengths that cover the text exactly, which is what the text system
    /// requires — a gap is a panic, not a wrong colour.
    fn json_text(&self, text: &str) -> gpui::StyledText {
        let t = self.t();
        let runs: Vec<gpui::TextRun> = crate::workspace::json_runs(text)
            .into_iter()
            .map(|(len, role)| gpui::TextRun {
                len,
                font: gpui::Font {
                    family: self.font_family.clone().into(),
                    features: Default::default(),
                    fallbacks: None,
                    weight: Default::default(),
                    style: Default::default(),
                },
                color: t.json_role(role).into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            })
            .collect();
        // The SIZE comes from the element this sits in, not from the run: a
        // `TextRun` names a family and a colour, and the parent's `text_size`
        // is what the layout measures against.
        gpui::StyledText::new(SharedString::from(text.to_string())).with_runs(runs)
    }

    fn json_el(&self, tab: &Tab, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (t, ms) = (self.t(), self.scale);
        let tab_id = tab.id;
        let can_edit = self.meta(&tab.driver).map_or(false, |m| m.caps.edit)
            && tab.object.is_some();
        // `to_string_pretty` is fixed at two spaces, so the indent is chosen by
        // handing the formatter the exact run of spaces to use.
        let pad = " ".repeat(self.json_indent as usize);
        let render = |v: &Value| -> String {
            let mut buf = Vec::new();
            let fmt = serde_json::ser::PrettyFormatter::with_indent(pad.as_bytes());
            let mut ser = serde_json::Serializer::with_formatter(&mut buf, fmt);
            match serde::Serialize::serialize(v, &mut ser) {
                Ok(()) => String::from_utf8(buf).unwrap_or_else(|_| "{}".into()),
                Err(_) => "{}".into(),
            }
        };

        let mut out = div()
            .id("json-view")
            .track_scroll(&self.json_scroll)
            .size_full()
            .overflow_y_scroll()
            .p_2();
        // One block per DOCUMENT rather than one blob for all of them. A blob
        // can be read and nothing in it can be pointed at; a document that can
        // be pointed at is a document that can be edited.
        for i in 0..tab.rows.len().min(200) {
            let doc = tab.document(i);
            let editing = tab.editing_doc == Some(i);
            let group = SharedString::from(format!("jdoc-g-{tab_id}-{i}"));
            let mut block = div()
                .group(group.clone())
                .flex()
                .flex_col()
                .w_full()
                .py_1()
                .border_b_1()
                .border_color(t.border());
            let text = render(&doc);
            // The number stays; "copy" and "edit" come out UNDER THE POINTER.
            // Two hundred documents each carrying two controls is four hundred
            // links down the view, and the eye reads the column of them before
            // it reads any of the data.
            // ONE ROW, THREE LINKS OF THE SAME KIND.
            //
            // They were three different things in three places: a copy drawn
            // by hand in the accent colour, and two buttons in a wrapper of
            // their own that put them on another line. Three controls that
            // do three comparable things read as three of a kind or they
            // read as a mess, and the mess is what was there.
            //
            // All three come out UNDER THE POINTER together: two hundred
            // documents each carrying three controls is six hundred links
            // down the view, and the eye reads the column of them before it
            // reads any of the data.
            // GLYPHS, with their sentences on hover — the same four as the
            // tree's, because they are the same four things done to the same
            // record, and a view that spells them out while the other draws
            // them is two vocabularies for one set of actions.
            let mut links = div().flex().items_center().gap_1();
            links = links.child(self.row_action(
                format!("jcopy-{tab_id}-{i}"),
                "\u{f0c5}",
                "ui.copy",
                t.muted(),
                cx.listener({
                    let text = text.clone();
                    move |this, _, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.clone()));
                        this.toast(this.tr("toast.copied").to_string(), false);
                        cx.notify();
                    }
                }),
            ));
            if can_edit && !editing {
                links = links
                    .child(self.row_action(
                        format!("jedit-{tab_id}-{i}"),
                        "\u{f044}",
                        "ui.edit",
                        t.muted(),
                        cx.listener(move |this, _, _, cx| {
                            this.begin_doc_edit(tab_id, i, false, cx);
                        }),
                    ))
                    .child(self.row_action(
                        format!("jedit-all-{tab_id}-{i}"),
                        "\u{f0ae}",
                        "ui.edit_row",
                        t.muted(),
                        cx.listener(move |this, _, _, cx| {
                            this.begin_doc_edit(tab_id, i, true, cx);
                        }),
                    ))
                    .child(self.row_action(
                        format!("jdel-{tab_id}-{i}"),
                        "\u{f1f8}",
                        "menu.delete_row",
                        t.error(),
                        cx.listener(move |this, _, _, cx| {
                            this.propose_write(tab_id, i, Vec::new(), true, cx);
                            cx.notify();
                        }),
                    ));
            }
            // FOLDED UNTIL SOMEBODY OPENS IT.
            //
            // A page of fifty documents printed in full is a page nobody can
            // find anything in: one record ran to eighty lines and the
            // second one started below the fold. Folded, the view is a list
            // of records again, and the caret on each says it has more.
            //
            // The same `expanded` set the tree uses, so a record opened in
            // one view is open in the other — it is the same record, and
            // "this one is open" is a fact about it rather than about the
            // view it is being read in.
            let open = tab.expanded.contains(&i);
            let head = div()
                .id(SharedString::from(format!("jhead-{tab_id}-{i}")))
                .flex()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .hover(|d| d.bg(t.hover_mark()))
                .child(self.small(format!("{}", i + 1), t.row_number()))
                .child(self.small(if open { "\u{f0d7}" } else { "\u{f0da}" }, t.muted()))
                // WHAT IS IN IT, while it is shut. `{6}` on fifty lines is a
                // list of things that cannot be told apart.
                .children((!open).then(|| {
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(ms.small())
                        .text_color(t.fg())
                        .child(SharedString::from(crate::workspace::doc_preview(&doc, 400)))
                }))
                .children(open.then(|| div().flex_1()))
                // ALWAYS THERE, never revealed on hover.
                //
                // They used to appear only while the pointer was over the
                // record, and they sit at the far right — so reaching them
                // meant travelling the width of the row, and anything that
                // took the pointer off the group on the way made them vanish
                // under it. A control that disappears as you reach for it is
                // worse than a row of quiet links.
                .child(div().flex_none().child(links))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(tb) = this.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if !tb.expanded.remove(&i) {
                            tb.expanded.insert(i);
                        }
                    }
                    cx.notify();
                }));
            block = block.child(head);
            // Shut, and not being edited: the head is the whole of it.
            if !open && !editing {
                out = out.child(block);
                continue;
            }

            if editing {
                // Every writable field at once. Saving sends only what CHANGED,
                // as a single `row.write` — one classification, one
                // confirmation, one audit row for one document.
                for (ci, col) in tab.columns.iter().enumerate() {
                    let Some(input) = self.inputs.get(&(tab_id, format!("doc-{}", col.name)))
                    else {
                        // Not editable: shown, so the document still reads whole.
                        let shown = tab
                            .rows
                            .get(i)
                            .and_then(|r| r.get(ci))
                            .map(|v| preview(v))
                            .unwrap_or_default();
                        block = block.child(
                            div()
                                .flex()
                                .gap_2()
                                .py(px(1.0))
                                .child(div().w(px(ms.base() * 9.0)).flex_none().child(
                                    self.small(col.name.clone(), t.muted()),
                                ))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(ms.small())
                                        .text_color(t.muted())
                                        .child(SharedString::from(shown)),
                                ),
                        );
                        continue;
                    };
                    block = block.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .py(px(1.0))
                            .child(
                                div()
                                    .w(px(ms.base() * 9.0))
                                    .flex_none()
                                    .child(self.small(col.name.clone(), t.fg())),
                            )
                            // `min_w_0`, or a field holding a long value
                            // refuses to shrink and the row runs off the
                            // pane — across the rows beside it.
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(self.field(ms.small(), input.clone())),
                            ),
                    );
                }
                block = block.child(
                    div()
                        .flex()
                        .gap_2()
                        .py_1()
                        .child(
                            btn(t, ms, format!("jsave-{tab_id}-{i}"), self.tr("ui.save"), Btn::Secondary)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.commit_doc_edit(tab_id, cx);
                                    cx.notify();
                                })),
                        )
                        .child(
                            btn(t, ms, format!("jcancel-{tab_id}-{i}"), self.tr("ui.cancel"), Btn::Quiet)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(tb) =
                                        this.tabs.iter_mut().find(|x| x.id == tab_id)
                                    {
                                        tb.editing_doc = None;
                                    }
                                    cx.notify();
                                })),
                        ),
                );
            } else {
                // A long line is scrolled to, not wrapped: a JSON document
                // rewrapped at the window's edge stops lining up, and lining up
                // is what reading it as a tree depends on.
                block = block.child(
                    div()
                        .id(SharedString::from(format!("jdoc-{tab_id}-{i}")))
                        .w_full()
                        .overflow_x_scroll()
                        .child(
                            div()
                                .whitespace_nowrap()
                                .text_size(ms.small())
                                .child(self.json_text(&text)),
                        ),
                );
            }
            out = out.child(block);
        }
        self.scrolled_y(&self.json_scroll.clone(), "json", out.into_any_element(), cx)
    }

    /// The bottom: one status line, and a drawer under it when something is
    /// asked for.
    ///
    /// THREE STRIPS BECAME ONE. The console carried its own bar with its own
    /// heading, the tasks another, the status line a third — all three present
    /// whether they held anything or not, which at the default text size was
    /// about a fifth of the window spent saying what the strips were rather
    /// than showing anything. The counters in the status line are the way in:
    /// they say how much there is and open the page that holds it.
    fn bottom_el(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (t, ms) = (self.t(), self.scale);
        let mut out = div().flex().flex_col().w_full().flex_none();
        let Some(which) = self.drawer else {
            return out.child(self.status_el(cx));
        };

        // The page chooser, and a way out of it.
        let mut tabs = div()
            .flex()
            .items_center()
            .gap_2()
            .w_full()
            .px_3()
            .py_1()
            .flex_none()
            .bg(t.panel())
            .border_t_1()
            .border_color(t.border());
        for page in [Drawer::Tasks, Drawer::Log, Drawer::Command] {
            tabs = tabs.child(
                chip(t, ms, format!("drawer-{}", page.id()), self.tr(page.key()), page == which)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.drawer = Some(page);
                        if page == Drawer::Log {
                            this.log_unread = 0;
                        }
                        cx.notify();
                    })),
            );
        }
        tabs = tabs.child(div().flex_1()).child(
            btn(t, ms, "drawer-close", "\u{f00d}", Btn::Quiet).on_click(cx.listener(
                |this, _, _, cx| {
                    this.drawer = None;
                    cx.notify();
                },
            )),
        );
        out = out.child(tabs);

        // The page itself, at a FIXED height. A drawer that grows with its
        // content takes the result's room without being asked, and the result
        // is what the window is for.
        let drawer_h = f32::from(ms.line_h()) * 7.0;
        let mut body = crate::widgets::scroll("drawer-body").outer(|d| {
            d.w_full()
                // A FIXED height, not a share of what is left: the drawer is
                // seven lines whatever is in it, and a drawer that grew with
                // its content would push the grid off the screen.
                .h(px(drawer_h))
                .flex_none()
                // AND the basis, or the height is ignored. The helper sets
                // `flex_1`, which sets a flex-basis of ZERO — and a definite
                // basis is what a flex item's main size comes from, so in
                // this column the drawer came out nought pixels tall with its
                // tabs above an empty strip. `flex_none` only turns off
                // growing and shrinking; it does not put the basis back.
                .flex_basis(px(drawer_h))
                .bg(t.panel())
                .px_3()
                .py_1()
        });
        match which {
            Drawer::Tasks => {
                if self.tasks.is_empty() {
                    body = body.child(self.empty_state("empty.tasks", "empty.tasks_hint"));
                }
                for task in self.tasks.iter().rev() {
                    let (id, running, call) = (task.id, task.running(), task.call_id);
                    let mut row = div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .w_full()
                        .child(self.line_in(
                            task.label.clone(),
                            ms.small(),
                            if task.failed() { t.error() } else { t.fg() },
                            ms.base() * 20.0,
                        ))
                        .child(self.small(fmt_duration(task.duration()), t.muted()));
                    // Stoppable from here too: this is where somebody looks
                    // when something is taking too long.
                    if let (true, Some(call_id)) = (running, call) {
                        row = row.child(
                            btn(t, ms, format!("drawer-stop-{id}"), "\u{f00d}", Btn::Quiet)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.ask(
                                        Pending::Ignore("cancel"),
                                        "query.cancel",
                                        json!({ "call_id": call_id }),
                                    );
                                    cx.notify();
                                })),
                        );
                    }
                    body = body.child(
                        div()
                            .flex()
                            .flex_col()
                            .w_full()
                            .child(row)
                            // A failure keeps its WHOLE message: the point of
                            // keeping a failed task is that it is read.
                            .when_some(task.error.clone(), |d, e| {
                                d.child(
                                    div()
                                        .pl_3()
                                        .text_size(ms.tiny())
                                        .text_color(t.error())
                                        .child(SharedString::from(e)),
                                )
                            }),
                    );
                }
            }
            Drawer::Log => {
                if self.log.is_empty() {
                    body = body.child(self.empty_state("empty.log", "empty.log_hint"));
                }
                for (level, text) in self.log.iter().rev() {
                    let colour = match level.as_str() {
                        "error" => t.error(),
                        "warn" => t.warning(),
                        _ => t.muted(),
                    };
                    body = body.child(
                        div()
                            .w_full()
                            .text_size(ms.small())
                            .text_color(colour)
                            .child(SharedString::from(text.clone())),
                    );
                }
            }
            Drawer::Command => {
                // The same answer the line will be sent to, so the prompt
                // cannot name one database while the statement goes to another.
                let target = self.target_conn().unwrap_or_else(|| "nothing connected".into());
                body = body.child(
                    div()
                        // Its OWN key context, so `up` here walks the history
                        // and `up` in the grid still moves a row. The field
                        // inside carries `TextInput`; both are on the path, and
                        // a binding named for either one matches.
                        .key_context("Console")
                        .on_action(cx.listener(|this, _: &ConsolePrev, _, cx| {
                            this.step_console_history(true, cx)
                        }))
                        .on_action(cx.listener(|this, _: &ConsoleNext, _, cx| {
                            this.step_console_history(false, cx)
                        }))
                        .flex()
                        .items_center()
                        .gap_2()
                        .w_full()
                        .child(self.small(format!("{target}>"), t.accent()))
                        .child(div().flex_1().child(self.field(ms.small(), self.console.clone()))),
                );
                body = body.child(self.small(
                    format!("{}", self.lang.tr("console.hint")),
                    t.muted(),
                ));
                // The confirmation. The REASON is the sentence, not a title bar.
                if let Some((_, statement, reason)) = &self.confirm {
                    body = body.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .my_1()
                            .p_2()
                            .border_1()
                            .border_color(t.error())
                            .child(self.small(reason.clone(), t.error()))
                            .child(self.small(statement.clone(), t.fg()))
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .child(
                                        btn(t, ms, "confirm-run", self.tr("write.run_it"), Btn::Danger)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let Some((conn, stmt, _)) = this.confirm.take() {
                                                    this.run_statement_approved(&conn, &stmt, cx);
                                                    this.console
                                                        .update(cx, |i, cx| i.set_text("", cx));
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        btn(t, ms, "confirm-cancel", self.tr("result.cancel"), Btn::Quiet)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm = None;
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    );
                }
            }
        }
        out.child(body).child(self.status_el(cx))
    }

    fn status_el(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (t, ms) = (self.t(), self.scale);
        let failed = self.tasks.iter().filter(|x| x.failed()).count();
        let running = self.tasks.iter().filter(|x| x.running()).count();
        let last = self
            .tasks
            .iter()
            .rev()
            .find(|x| !x.running())
            .map(|x| format!("{} · {}", x.label, fmt_duration(x.duration())))
            .unwrap_or_default();
        div()
            .flex()
            .items_center()
            .justify_between()
            .w_full()
            .h(px(self.scale.status_h()))
            .px_3()
            .bg(t.status())
            .border_t_1()
            .border_color(t.border())
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(self.small(self.status.clone(), t.muted()))
                    .child(self.small(last, t.muted())),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(self.small(
                        if self.store_ok { "store ok" } else { "no store" },
                        if self.store_ok { t.muted() } else { t.warning() },
                    ))
                    // The three counters, and each one OPENS the page that
                    // holds what it counts. They used to be three numbers
                    // nobody could follow: "2 failed" with no way to see which
                    // two is a number that only worries somebody.
                    .children((running > 0).then(|| {
                        btn(
                            t,
                            ms,
                            "st-running",
                            format!("{running} {}", self.lang.tr("bottom.running")),
                            Btn::Quiet,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.drawer = Some(Drawer::Tasks);
                            cx.notify();
                        }))
                    }))
                    .children((failed > 0).then(|| {
                        btn(
                            t,
                            ms,
                            "st-failed",
                            format!("{failed} {}", self.lang.tr("tasks.failed")),
                            Btn::Danger,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.drawer = Some(Drawer::Tasks);
                            cx.notify();
                        }))
                    }))
                    // Zero is not drawn: a permanent "0 unread" teaches the eye
                    // to skip the place where the number appears.
                    // WAITING. Louder than the rest, because something is
                    // held up until a person answers.
                    .children((!self.approvals.is_empty()).then(|| {
                        btn(
                            t,
                            ms,
                            "st-approvals",
                            format!("{} {}", self.approvals.len(), self.lang.tr("approve.title")),
                            Btn::Danger,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.go_rail(Rail::Audit, cx);
                        }))
                    }))
                    .children((self.log_unread > 0).then(|| {
                        btn(
                            t,
                            ms,
                            "st-unread",
                            format!("{} {}", self.log_unread, self.lang.tr("bottom.unread")),
                            Btn::Quiet,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.drawer = Some(Drawer::Log);
                            this.log_unread = 0;
                            cx.notify();
                        }))
                    }))
                    .child(
                        btn(t, ms, "st-command", self.tr("console.title"), Btn::Quiet).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.drawer = match this.drawer {
                                    Some(Drawer::Command) => None,
                                    _ => Some(Drawer::Command),
                                };
                                cx.notify();
                            }),
                        ),
                    ),
            )
    }
}

/// A field's colours, taken from the theme like everything else. The selection
/// is `Visual` — selected TEXT — which is the same role the grid uses for a
/// selected row and a different one from a selected list entry.
fn input_colors(t: &Theme) -> InputColors {
    InputColors {
        text: t.fg(),
        placeholder: t.muted(),
        cursor: t.accent(),
        selection: t.selection_bg(),
        background: t.base(),
        border: t.border(),
    }
}

/// The glyph for a driver, by the shape of what it is rather than by a list of
/// names: the engine says whether it is relational, and that is the only
/// distinction a one-character icon can honestly carry.
/// The glyph beside a tab's name.
///
/// ONE glyph for every driver, deliberately. This was a `match` whose three
/// arms returned the same codepoint — a function pretending to make a decision
/// it was not making, and the first thing anybody would do with it is add a
/// fourth arm and believe the other three. A per-driver icon needs icons that
/// exist in the icon font for every driver the engine can grow, including the
/// external ones, which is a promise this cannot keep; the DRIVER'S NAME is
/// already on the row next to it and says more than a logo would.
const DB_GLYPH: &str = "\u{f1c0}";

impl Workspace {
    /// The corner messages. They stack upward from the bottom right, newest
    /// nearest the corner, and they do not take clicks: nothing is hidden
    /// behind one for longer than it lasts.
    fn toasts_el(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if self.toasts.is_empty() {
            return None;
        }
        let t = self.t();
        let ms = self.scale;
        let inset = self.scale.toast_inset();
        let mut stack = div()
            .absolute()
            .right(px(inset))
            // ABOVE the status bar, not over it. They sat on the bottom edge
            // and covered the one line that says what the window is doing.
            .bottom(px(inset + ms.status_h()))
            .flex()
            .flex_col()
            .gap_1();
        for x in self.toasts.iter().rev().take(5) {
            let id = x.id;
            stack = stack.child(
                div()
                    .id(SharedString::from(format!("toast-{id}")))
                    .px_3()
                    .py_1()
                    // A width, so a long message WRAPS instead of running off
                    // the window: an engine's refusal is a sentence, and the
                    // half of it that mattered was the half off the screen.
                    .max_w(px(ms.base() * 36.0))
                    .cursor_pointer()
                    // A bad one carries the error colour in its background as
                    // well, faintly: red text on the panel is easy to miss
                    // when the eye is on the grid.
                    .bg(if x.bad {
                        Theme::mix(t.error(), t.panel(), 0.12)
                    } else {
                        t.panel()
                    })
                    .border_l_2()
                    .border_color(if x.bad { t.error() } else { t.accent() })
                    .text_size(ms.body())
                    .text_color(if x.bad { t.error() } else { t.fg() })
                    .child(SharedString::from(x.text.clone()))
                    // Dismissed by a click. A message worth reading is
                    // sometimes in the way of the thing it is about.
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toasts.retain(|y| y.id != id);
                        cx.notify();
                    })),
            );
        }
        Some(stack.into_any_element())
    }

    /// "It is still working" — the three answers, and what each one does.
    ///
    /// A card rather than a toast: a toast expires, and this is a question.
    /// Three buttons rather than two, because "cancel" is ambiguous here —
    /// cancel the disconnect, or cancel the query? Both are real answers, so
    /// both are offered by name.
    /// THE FORM FOR A SCHEMA CHANGE, built from what the driver asked for.
    ///
    /// There is no branch here on which operation it is. The op carries its
    /// holes, each hole carries the KIND of thing that goes in it, and this
    /// draws a box, a list of the dialect's types, a list of the table's
    /// columns or a tick accordingly. That is the whole of why the engine
    /// declares them: a client that knew `add_column` takes a name and a
    /// type would need teaching again for every operation added.
    fn ddl_el(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let form = self.ddl.as_ref()?;
        let (t, ms) = (self.t(), self.scale);
        let driver = self.live(&form.conn).map(|l| l.driver.clone()).unwrap_or_default();
        let types = self.meta(&driver).map(|m| m.types.clone()).unwrap_or_default();
        let columns = self.table_columns(&form.conn, &form.table, form.schema.as_deref());
        let mut card = div()
            .occlude()
            .w(px(ms.base() * 46.0))
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .bg(t.raised())
            .border_1()
            .border_color(t.accent())
            .child(
                div()
                    .text_size(ms.body())
                    .text_color(t.title())
                    .child(SharedString::from(form.label.clone())),
            )
            // WHAT IT IS ABOUT, named in full: the table, and the column
            // the menu was opened on. A form that says only "users" leaves
            // somebody who opened it from the wrong row to find out after
            // the statement is written.
            .child(self.small(
                {
                    let where_ = match form.schema.as_deref() {
                        Some(sc) if !sc.is_empty() => format!("{sc}.{}", form.table),
                        _ => form.table.clone(),
                    };
                    if form.column.is_empty() {
                        where_
                    } else {
                        format!("{where_}.{}", form.column)
                    }
                },
                t.muted(),
            ));
        for (i, ask) in form.asks.iter().enumerate() {
            let mut row = div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w(px(ms.base() * 8.0))
                        .flex_none()
                        .child(self.small(ask.label.clone(), t.muted())),
                );
            row = match &ask.kind {
                // A TICK, not a box: a flag has two states and typing one of
                // them out is a way to get it wrong.
                lode_proto::AskKind::Flag { .. } => {
                    let on = form.flags.get(i).copied().unwrap_or(false);
                    row.child(self.tick_el(format!("ddl-flag-{i}"), on, cx.listener(move |this, _, _, cx| {
                        if let Some(f) = this.ddl.as_mut() {
                            if let Some(v) = f.flags.get_mut(i) {
                                *v = !*v;
                            }
                        }
                        cx.notify();
                    })))
                }
                // A REPEATING GROUP: a line per row, and a way to add one.
                //
                // Each cell is whatever the ROW asked for — a box, a tick —
                // so a dialect whose column declaration grows a field gets
                // it drawn here without this knowing what it is.
                lode_proto::AskKind::Rows { row: shape } => {
                    let count = form.rows.get(&i).map(|r| r.len()).unwrap_or(0);
                    let mut group = div().flex().flex_col().flex_1().min_w_0().gap_1();
                    for r in 0..count {
                        let mut line = div().flex().items_center().gap_1();
                        for (fi, f) in shape.asks.iter().enumerate() {
                            line = match &f.kind {
                                lode_proto::AskKind::Flag { .. } => {
                                    let on = form
                                        .rows
                                        .get(&i)
                                        .and_then(|rs| rs.get(r))
                                        .and_then(|fs| fs.get(fi))
                                        .copied()
                                        .unwrap_or(false);
                                    line.child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .flex_none()
                                            .child(self.tick_el(
                                                format!("ddl-row-{i}-{r}-{fi}"),
                                                on,
                                                cx.listener(move |this, _, _, cx| {
                                                    if let Some(v) = this
                                                        .ddl
                                                        .as_mut()
                                                        .and_then(|f| f.rows.get_mut(&i))
                                                        .and_then(|rs| rs.get_mut(r))
                                                        .and_then(|fs| fs.get_mut(fi))
                                                    {
                                                        *v = !*v;
                                                    }
                                                    cx.notify();
                                                }),
                                            ))
                                            .child(self.small(f.label.clone(), t.muted())),
                                    )
                                }
                                _ => {
                                    let Some(input) = self.inputs.get(&(0, format!("ddl-{i}-{r}-{}", f.key)))
                                    else {
                                        continue;
                                    };
                                    line.child(div().flex_1().min_w_0().child(self.field(ms.small(), input.clone())))
                                }
                            };
                        }
                        // The last row cannot be taken away: a table with no
                        // columns is not a table.
                        if count > 1 {
                            line = line.child(
                                div()
                                    .id(SharedString::from(format!("ddl-row-drop-{i}-{r}")))
                                    .flex_none()
                                    .cursor_pointer()
                                    .child(self.action_tight("\u{f068}", t.muted()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(rs) = this.ddl.as_mut().and_then(|f| f.rows.get_mut(&i)) {
                                            if rs.len() > 1 {
                                                rs.remove(r);
                                            }
                                        }
                                        cx.notify();
                                    })),
                            );
                        }
                        group = group.child(line);
                    }
                    let shape = shape.clone();
                    group = group.child(
                        btn(t, ms, format!("ddl-row-add-{i}"), self.tr("ddl.add_row"), Btn::Link).on_click(
                            cx.listener(move |this, _, _, cx| {
                                let next = this
                                    .ddl
                                    .as_ref()
                                    .and_then(|f| f.rows.get(&i))
                                    .map(|r| r.len())
                                    .unwrap_or(0);
                                this.ddl_row_inputs(i, next, &shape, cx);
                                if let Some(rs) = this.ddl.as_mut().and_then(|f| f.rows.get_mut(&i)) {
                                    rs.push(vec![false; shape.asks.len()]);
                                }
                                cx.notify();
                            }),
                        ),
                    );
                    row.items_start().child(group)
                }
                _ => {
                    let Some(input) = self.inputs.get(&(0, format!("ddl-{i}"))) else {
                        return None;
                    };
                    row.child(div().flex_1().child(self.field(ms.small(), input.clone())))
                }
            };
            card = card.child(row);
            // WHAT THERE IS TO PICK FROM, under the box it fills: the
            // dialect's types, or the table's columns. Still a box, because
            // a list that cannot be typed past is a list that is wrong for
            // somebody — `numeric(12, 2)` is not in any list.
            let picks: Vec<String> = match ask.kind {
                lode_proto::AskKind::Type => types
                    .iter()
                    .map(|ty| match ty.args {
                        0 => ty.name.clone(),
                        1 => format!("{}(n)", ty.name),
                        _ => format!("{}(p, s)", ty.name),
                    })
                    .collect(),
                lode_proto::AskKind::Column | lode_proto::AskKind::Columns => columns.clone(),
                _ => Vec::new(),
            };
            if !picks.is_empty() {
                let add = matches!(ask.kind, lode_proto::AskKind::Columns);
                card = card.child(
                    crate::widgets::scroll(SharedString::from(format!("ddl-picks-{i}")))
                        .outer(|d| d.max_h(ms.line_h() * 5.0))
                        .children(picks.into_iter().map(|p| {
                            let text = p.clone();
                            div()
                                .id(SharedString::from(format!("ddl-pick-{i}-{p}")))
                                .px_2()
                                .py(px(1.0))
                                .cursor_pointer()
                                .text_size(ms.small())
                                .text_color(t.fg())
                                .hover(|d| d.bg(t.hover_mark()))
                                .child(SharedString::from(p))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let Some(input) =
                                        this.inputs.get(&(0, format!("ddl-{i}"))).cloned()
                                    else {
                                        return;
                                    };
                                    let text = text.clone();
                                    input.update(cx, |x, cx| {
                                        // A LIST of columns grows; anything
                                        // else is replaced. Picking a second
                                        // column for an index means both, and
                                        // picking a second type means the
                                        // second one.
                                        let now = x.text().to_string();
                                        let next = if add && !now.trim().is_empty() {
                                            format!("{now}, {text}")
                                        } else {
                                            text
                                        };
                                        x.set_text(next, cx);
                                    });
                                    cx.notify();
                                }))
                                .into_any_element()
                        })),
                );
            }
        }
        card = card.child(
            div()
                .flex()
                .gap_2()
                .pt_1()
                .child(
                    btn(t, ms, "ddl-ok", self.tr("ddl.write"), Btn::Primary).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.write_ddl(cx);
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    btn(t, ms, "ddl-no", self.tr("ui.cancel"), Btn::Quiet).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.ddl = None;
                            cx.notify();
                        },
                    )),
                ),
        );
        Some(
            div()
                .absolute()
                .top(px(ms.palette_top()))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(card)
                .into_any_element(),
        )
    }

    /// The columns of a table this client has already been told about.
    ///
    /// From the structure it holds, not from a fresh question: the form is
    /// opened from the tree, which is the thing that was filled in by that
    /// structure in the first place.
    fn table_columns(&self, conn: &str, table: &str, schema: Option<&str>) -> Vec<String> {
        // The same key the tree files its columns under — see where
        // `Pending::NodeColumns` is asked for.
        let _ = schema;
        let key = format!("{conn}/table/{table}");
        self.node_fields
            .get(&key)
            .map(|f| f.iter().map(|c| c.name.clone()).collect())
            .unwrap_or_default()
    }

    fn busy_el(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let (name, busy) = self.confirm_disconnect.clone()?;
        let (t, ms) = (self.t(), self.scale);
        let title = self
            .lang
            .tr("busy.title")
            .replace("{name}", &name)
            .replace("{n}", &busy.len().to_string());
        let (a, b) = (name.clone(), name);
        Some(
            div()
                .absolute()
                .top(px(ms.palette_top()))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .occlude()
                        .w(px(ms.base() * 40.0))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_3()
                        .bg(t.raised())
                        .border_1()
                        .border_color(t.warning())
                        .child(div().text_size(ms.body()).text_color(t.fg()).child(title))
                        // WHICH statements, by the names their tabs carry: a
                        // count alone leaves somebody guessing whether it is
                        // the one they care about.
                        .children(busy.iter().take(5).map(|b| {
                            self.small(format!("\u{2022} {b}"), t.muted())
                        }))
                        .child(self.small(self.lang.tr("busy.note"), t.muted()))
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .pt_1()
                                .child(
                                    btn(t, ms, "busy-wait", self.tr("busy.wait"), Btn::Secondary)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirm_disconnect = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    btn(t, ms, "busy-cancel", self.tr("busy.cancel"), Btn::Primary)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.cancel_running_on(&a);
                                            this.disconnect_now(&a);
                                            this.confirm_disconnect = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    btn(t, ms, "busy-anyway", self.tr("busy.anyway"), Btn::Danger)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.disconnect_now(&b);
                                            this.confirm_disconnect = None;
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// The context menu, where the pointer opened it.
    ///
    /// Drawn LAST and absolutely placed, like the palette — it is the same
    /// shape of thing, and two overlays with two sets of rules would drift. It
    /// `occlude`s, so a click on it never also reaches what is beneath.
    fn menu_el(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let open = self.menu.as_ref()?;
        let (t, ms) = (self.t(), self.scale);
        let items = open.items();
        let mut list = div()
            .flex()
            .flex_col()
            .w(px(ms.base() * 18.0))
            .bg(t.raised())
            .border_1()
            .border_color(t.divider())
            .py(px(2.0));
        for (n, item) in items.iter().enumerate() {
            let on = n == open.sel;
            let act = item.act.clone();
            let enabled = item.enabled;
            list = list.child(
                div()
                    .id(SharedString::from(format!("menu-{n}")))
                    .flex()
                    .items_center()
                    .h(px(ms.control_h()))
                    .px_2()
                    .text_size(ms.small())
                    // A line that cannot be used is DIMMED, not missing: a menu
                    // whose length changes with the state is a menu nobody
                    // learns the shape of.
                    .text_color(if !enabled {
                        t.disabled()
                    } else if on {
                        t.fg()
                    } else {
                        t.muted()
                    })
                    .when(on && enabled, |d| {
                        d.bg(t.selected_mark()).border_l_2().border_color(t.accent())
                    })
                    .when(!(on && enabled), |d| {
                        d.border_l_2().border_color(gpui::transparent_black())
                    })
                    .when(enabled, |d| d.cursor_pointer().hover(|h| h.bg(t.hover_mark())))
                    // The catalogue's words, or the ENGINE's where the item
                    // carries its own — a driver's label for a schema change
                    // is not in this client's catalogue and cannot be.
                    .child(if item.key.is_empty() {
                        SharedString::from(item.words.clone())
                    } else {
                        self.tr(item.key)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if enabled {
                            this.menu = None;
                            this.run_menu(act.clone(), cx);
                        }
                    })),
            );
        }
        Some(
            div()
                .absolute()
                .left(px(open.at.0))
                .top(px(open.at.1))
                .occlude()
                .child(list)
                .into_any_element(),
        )
    }

    /// Open the menu for a target, where the pointer is.
    fn open_menu(
        &mut self,
        target: crate::menu::Target,
        at: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.menu = Some(crate::menu::Open::new(target, (f32::from(at.x), f32::from(at.y))));
        cx.notify();
    }

    /// Carry out one item. Every arm is something that already existed and had
    /// no way of being asked for.
    fn run_menu(&mut self, act: crate::menu::Act, cx: &mut Context<Self>) {
        use crate::menu::{Act, SavedKind};
        match act {
            Act::Connect(name) => self.connect(&name),
            Act::Disconnect(name) => self.disconnect(&name),
            Act::EditConnection(name) => {
                if let Some(c) = self.saved.iter().find(|c| c.name == name) {
                    let (n, d, sp) = (c.name.clone(), c.driver.clone(), c.spec.clone());
                    self.open_form(Some((n, d, sp)), cx);
                }
            }
            Act::RemoveConnection(name) => {
                self.confirm_conn_rm = Some((name.clone(), None));
                self.ask(
                    Pending::ConnQueryCount { name: name.clone() },
                    "store.queries.list",
                    json!({ "conn": name }),
                );
            }
            Act::Ddl { conn, table, schema, field, op, index } => {
                self.open_ddl(&conn, &table, schema.as_deref(), &field, &op, index, cx);
            }
            Act::MoveToFolder(name) => {
                // The naming row again, with the folder it is in now as the
                // suggestion — moving a connection between two folders is
                // mostly typing the other one's name.
                let now = self
                    .saved
                    .iter()
                    .find(|c| c.name == name)
                    .and_then(|c| c.group.clone())
                    .unwrap_or_default();
                self.naming = Some(NameFor::Folder(name));
                self.save_name.update(cx, |i, cx| i.set_text(now, cx));
            }
            Act::RefreshConnection(name) => {
                if let Some(l) = self.live(&name) {
                    let conn_id = l.conn_id;
                    self.ask(
                        Pending::Structure { name: name.clone() },
                        "schema.structure",
                        json!({ "conn_id": conn_id }),
                    );
                }
            }
            Act::CopyText(text) => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                self.toast(self.tr("toast.copied").to_string(), false);
            }
            Act::OpenNode { conn, name, schema, kind } => {
                self.open_object(&conn, &name, schema.as_deref(), &kind, cx)
            }
            Act::InsideNode { conn, name, schema, kind } => {
                let key = format!("{conn}/{kind}/{name}");
                self.toggle_inside(&key, &conn, &name, schema.as_deref(), &kind);
                cx.notify();
            }
            Act::CopyDdl { conn, name, schema } => {
                // The DDL is the ENGINE's answer, not a string this client can
                // assemble: it is asked for, and the reply goes to the
                // clipboard — see `Pending::DdlCopy`.
                if let Some(l) = self.live(&conn) {
                    let conn_id = l.conn_id;
                    let objref = match &schema {
                        Some(s) => json!({ "name": name, "schema": s }),
                        None => json!({ "name": name }),
                    };
                    self.ask(
                        Pending::DdlCopy,
                        "schema.ddl",
                        json!({ "conn_id": conn_id, "object": objref }),
                    );
                } else {
                    self.toast(format!("{conn} is not connected"), true);
                }
            }
            Act::InsertIntoEditor(name) => self.insert_into_editor(&name, cx),
            Act::CopyRowTsv { tab, row } => self.copy_row_tsv(tab, row, cx),
            // The two SQL forms work off the row in front, which is why the
            // menu selects it first.
            Act::CopyRowSelect { tab, row } => {
                self.select_row(tab, row, cx);
                self.copy_row(false, cx);
            }
            Act::CopyRowInsert { tab, row } => {
                self.select_row(tab, row, cx);
                self.copy_row(true, cx);
            }
            Act::ShowRow { tab, row } => {
                if let Some(tb) = self.tabs.iter_mut().find(|t| t.id == tab) {
                    tb.selected = Some(row);
                    tb.detail = Some(row);
                }
                cx.notify();
            }
            Act::EditDoc { tab, row } => {
                self.select_row(tab, row, cx);
                self.begin_doc_edit(tab, row, true, cx);
            }
            Act::EditRow { tab, row } => {
                self.select_row(tab, row, cx);
                // The first editable column of that row: the menu says "edit
                // this row", and which cell it lands in is this client's to
                // choose.
                let col = self
                    .tabs
                    .iter()
                    .find(|t| t.id == tab)
                    .and_then(|t| {
                        (0..t.columns.len()).find(|c| crate::workspace::column_editable(t, *c))
                    });
                if let Some(col) = col {
                    self.begin_edit(tab, row, col, cx);
                }
            }
            Act::DeleteRow { tab, row } => self.propose_write(tab, row, Vec::new(), true, cx),
            Act::NewRow { tab } => self.begin_insert(tab, cx),
            Act::CloseTab(id) => self.close_tab(id),
            Act::CloseOtherTabs(id) => {
                let others: Vec<u64> =
                    self.tabs.iter().map(|t| t.id).filter(|x| *x != id).collect();
                for o in others {
                    self.close_tab(o);
                }
                cx.notify();
            }
            Act::DuplicateTab(id) => self.run_in_new_tab(id, cx),
            Act::OpenSaved { conn, name, kind } => match kind {
                SavedKind::Query => {
                    let sql = self
                        .live(&conn)
                        .and_then(|l| l.queries.iter().find(|q| q.name == name))
                        .map(|q| q.sql.clone());
                    if let Some(sql) = sql {
                        self.open_sql(&conn, &name, &sql, cx);
                    }
                }
                SavedKind::Chart => {
                    let sql = self
                        .live(&conn)
                        .and_then(|l| l.charts.iter().find(|c| c.name == name))
                        .map(|c| c.sql.clone());
                    if let Some(sql) = sql {
                        self.open_sql(&conn, &name, &sql, cx);
                    }
                }
                SavedKind::Board => self.open_board(&conn, &name, cx),
            },
            Act::RemoveSaved { conn, name, kind } => {
                let (method, pend) = match kind {
                    SavedKind::Query => (
                        "store.queries.remove",
                        Pending::SavedQueries { conn: conn.clone() },
                    ),
                    SavedKind::Chart => {
                        ("store.charts.remove", Pending::SavedCharts { conn: conn.clone() })
                    }
                    SavedKind::Board => {
                        ("store.dashboards.remove", Pending::Dashboards { conn: conn.clone() })
                    }
                };
                self.ask(pend, method, json!({ "conn": conn, "name": name }));
                self.toast(format!("removed: {name}"), false);
            }
        }
        cx.notify();
    }

    /// The command palette: one box, and everything this window can do ranked
    /// against what has been typed. ctrl-p opens it, escape leaves it,
    /// ctrl-n/ctrl-k move, enter or ctrl-y takes the one highlighted.
    fn palette_el(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.palette_open {
            return None;
        }
        let t = self.t();
        let ms = self.scale;
        let matches = self.palette_matches(cx);
        let sel = self.palette_sel.min(matches.len().saturating_sub(1));

        let mut list = div().flex().flex_col().max_h(px(ms.palette_h())).overflow_hidden();
        if matches.is_empty() {
            list = list.child(div().px_3().py_1().child(self.small(self.lang.tr("panel.nothing_matches"), t.muted())));
        }
        // The window SLIDES to the selection — see `palette_window`. It drew the
        // first fourteen, so ctrl-n fifteen times moved a highlight nobody
        // could see and enter took a command that was never on screen.
        let shown = crate::workspace::palette_window(sel, matches.len(), 14);
        let hint_w = ms.base() * 11.0;
        for (n, (idx, it)) in matches.iter().enumerate() {
            if !shown.contains(&n) {
                continue;
            }
            let on = n == sel;
            let act = it.act.clone();
            list = list.child(
                div()
                    .id(SharedString::from(format!("pal-{idx}")))
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py(px(3.0))
                    .cursor_pointer()
                    .when(on, |d| d.bg(t.selected_mark()).border_l_2().border_color(t.accent()))
                    .when(!on, |d| d.border_l_2().border_color(t.panel()))
                    .hover(|d| d.bg(t.hover_mark()))
                    .child(
                        // Both sides CUT at a real width. A long label pushed
                        // the shortcut off the right edge of the palette, so
                        // the one thing the row exists to teach was the first
                        // thing to go.
                        self.line_in(
                            it.label.clone(),
                            ms.body(),
                            t.fg(),
                            ms.base() * 48.5 - hint_w - ms.base() * 2.0,
                        ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(hint_w))
                            .truncate()
                            .text_size(ms.small())
                            .text_color(t.muted())
                            .child(SharedString::from(it.hint.clone())),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.palette_run(act.clone(), cx);
                        cx.notify();
                    })),
            );
        }

        Some(
            div()
                .absolute()
                .top(px(ms.palette_top()))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .key_context("Palette")
                        .w(px(ms.base() * 48.5))
                        .bg(t.panel())
                        .border_1()
                        .border_color(t.accent())
                        .flex()
                        .flex_col()
                        .child(div().px_2().py_1().child(self.field(ms.body(), self.palette_input.clone())))
                        .child(div().h(px(1.0)).w_full().bg(t.border()))
                        .child(list)
                        .child(
                            div().px_3().py(px(2.0)).child(self.small(
                                format!(
                                    "{} of {} \u{2014} ctrl-n / ctrl-k move, ctrl-y takes, esc leaves",
                                    // WHICH of them, not how many are drawn: "14
                                    // of 60" said the same thing at the top of
                                    // the list and at the bottom.
                                    sel + 1,
                                    matches.len()
                                ),
                                t.muted(),
                            )),
                        ),
                )
                .into_any_element(),
        )
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // How wide the dashboard canvas is, for the drag arithmetic. DERIVED
        // from the viewport rather than measured: GPUI lays out after the
        // element tree is built, so a width measured this frame would be last
        // frame's — and this is the same subtraction the layout below performs,
        // so the two cannot disagree about anything but a resize in flight.
        // rail + panel + the canvas's own padding.
        self.canvas_w = (f32::from(window.viewport_size().width) - self.grid_left() - 8.0).max(120.0);

        // The cell card, if one has just opened, gets the keyboard — so the
        // typing that follows a double click goes into the box rather than
        // into the grid's own shortcuts.
        if self.cell_focus {
            self.cell_focus = false;
            if let Some((_, ed)) = self.cell_editor.clone() {
                ed.update(cx, |ed, cx| ed.focus_at_end(window, cx));
            }
        }
        if self.doc_focus {
            self.doc_focus = false;
            if let Some((_, ed)) = self.doc_editor.clone() {
                ed.update(cx, |ed, cx| ed.focus_at_end(window, cx));
            }
        }

        // Toasts expire on the next frame they are late for; the pump redraws
        // often enough that nothing sits there after its time.
        let now = Instant::now();
        self.toasts.retain(|x| !x.expired(now));

        // Somebody asked for the keyboard back from a place with no `Window` —
        // the editor's escape. Here is the first moment there is one.
        if std::mem::take(&mut self.focus_back) {
            window.focus(&self.focus);
        }

        let t = self.t();

        let ms = self.scale;
        let root = div()
            .key_context("Workspace")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &PageDown, _, cx| this.move_row(20, cx)))
            .on_action(cx.listener(|this, _: &PageUp, _, cx| this.move_row(-20, cx)))
            .on_action(cx.listener(|this, _: &FirstRow, _, cx| this.move_row(isize::MIN, cx)))
            .on_action(cx.listener(|this, _: &LastRow, _, cx| this.move_row(isize::MAX, cx)))
            .on_action(cx.listener(|this, _: &NextTab, _, cx| this.step_tab(1, cx)))
            // A column's width at a time, so a press moves something visible.
            .on_action(cx.listener(|this, _: &ScrollLeft, _, cx| {
                this.scroll_grid(this.scale.col_w());
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ScrollRight, _, cx| {
                this.scroll_grid(-this.scale.col_w());
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &PrevTab, _, cx| this.step_tab(-1, cx)))
            .on_action(cx.listener(|this, _: &RunActive, _, cx| {
                if let Some(id) = this.tabs.get(this.active).map(|x| x.id) {
                    this.sync_tab_from_inputs(id, cx);
                    this.run_tab(id, cx);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleDetail, _, cx| {
                // Enter TAKES the menu's highlighted line when one is open; it
                // opens the row's detail otherwise.
                if let Some(act) = this.menu.as_ref().and_then(|m| m.chosen()) {
                    this.menu = None;
                    this.run_menu(act, cx);
                    return;
                }
                if let Some(tab) = this.tabs.get_mut(this.active) {
                    tab.detail = match tab.detail {
                        Some(_) => None,
                        None => tab.selected.or(Some(0)),
                    };
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &TogglePalette, window, cx| {
                this.palette_open = !this.palette_open;
                this.palette_sel = 0;
                if this.palette_open {
                    this.palette_input.update(cx, |i, cx| i.set_text(String::new(), cx));
                    let h = this.palette_input.read(cx).focus_handle.clone();
                    window.focus(&h);
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &NextRow, _, cx| {
                // In a menu, j and the down arrow move the MENU. Out of one
                // they move the grid, as before.
                if let Some(m) = this.menu.as_mut() {
                    m.step(1);
                    cx.notify();
                } else {
                    this.move_row(1, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &PrevRow, _, cx| {
                if let Some(m) = this.menu.as_mut() {
                    m.step(-1);
                    cx.notify();
                } else {
                    this.move_row(-1, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &Escape, window, cx| {
                // Escape leaves whatever is in front, innermost first.
                if this.menu.is_some() {
                    this.menu = None;
                } else if this.confirm_disconnect.is_some() {
                    // Escape on a question means the answer that CHANGES
                    // NOTHING, which here is to keep waiting.
                    this.confirm_disconnect = None;
                } else if this.ddl.is_some() {
                    this.ddl = None;
                } else if this.doc_editor.is_some() && this.doc_whole {
                    let active = this.tabs.get(this.active).map(|t| t.id);
                    if let Some(id) = active {
                        this.leave_doc_edit(id, cx);
                    }
                } else if this.cell_editor.is_some() {
                    // The CELL CARD, from anywhere. Its editor already leaves
                    // on escape, but only while it has the keyboard — and
                    // somebody who has clicked away and wants the card gone
                    // presses escape without thinking about where the focus
                    // is. A card that can only be dismissed from inside
                    // itself is a card that traps the one person who looked
                    // away from it.
                    let active = this.tabs.get(this.active).map(|t| t.id);
                    if let Some(tb) = this.tabs.iter_mut().find(|t| Some(t.id) == active) {
                        tb.editing = None;
                    }
                    this.cell_editor = None;
                } else if this.palette_open {
                    this.palette_open = false;
                } else if this.export_open {
                    this.export_open = false;
                } else if this.tabs.get(this.active).map_or(false, |x| x.detail.is_some()) {
                    if let Some(tab) = this.tabs.get_mut(this.active) {
                        tab.detail = None;
                    }
                } else {
                    // Nothing in front: take focus back from the text field, so
                    // the keys work again.
                    window.focus(&this.focus);
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &PaletteDown, _, cx| {
                this.palette_sel = this.palette_sel.saturating_add(1);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &PaletteUp, _, cx| {
                this.palette_sel = this.palette_sel.saturating_sub(1);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &NextCol, _, cx| this.step_col(1, cx)))
            .on_action(cx.listener(|this, _: &PrevCol, _, cx| this.step_col(-1, cx)))
            .on_action(cx.listener(|this, _: &CopyCell, _, cx| this.copy_cell(cx)))
            .on_action(cx.listener(|this, _: &CopyRowTsv, _, cx| {
                let what = this
                    .tabs
                    .get(this.active)
                    .and_then(|t| t.selected.or(t.detail).map(|r| (t.id, r)));
                match what {
                    Some((id, row)) => this.copy_row_tsv(id, row, cx),
                    None => this.toast(this.tr("toast.pick_row").to_string(), true),
                }
            }))
            .on_action(cx.listener(|this, _: &CopyPageTsv, _, cx| this.copy_page_tsv(cx)))
            .on_action(cx.listener(|this, _: &NewTab, _, cx| this.new_draft_tab(cx)))
            .on_action(cx.listener(|this, _: &CloseTab, _, cx| {
                if let Some(t) = this.tabs.get(this.active) {
                    let id = t.id;
                    this.close_tab(id);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &LastTab, _, cx| {
                let alive: Vec<u64> = this.tabs.iter().map(|t| t.id).collect();
                let now = this.tabs.get(this.active).map(|t| t.id).unwrap_or(0);
                if let Some(to) = crate::workspace::mru_next(&this.mru, now, &alive) {
                    this.go_tab_id(to, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &TogglePanel, _, cx| {
                this.panel_hidden = !this.panel_hidden;
                this.remember();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| this.open_settings(cx)))
            .on_action(cx.listener(|this, _: &NewConnection, _, cx| this.open_form(None, cx)))
            .on_action(cx.listener(|this, _: &ToggleExport, _, cx| {
                this.export_open = !this.export_open;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &PrevPage, _, cx| {
                this.page_by(-1);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &NextPage, _, cx| {
                this.page_by(1);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ShowAudit, _, cx| this.go_rail(Rail::Audit, cx)))
            .on_action(cx.listener(|this, _: &ShowTasks, _, cx| this.go_rail(Rail::Tasks, cx)))
            .on_action(cx.listener(|this, _: &Refresh, _, cx| {
                if let Some(t) = this.tabs.get(this.active) {
                    let id = t.id;
                    this.sync_tab_from_inputs(id, cx);
                    this.run_tab(id, cx);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &GoTab1, _, cx| this.go_tab_at(0, cx)))
            .on_action(cx.listener(|this, _: &GoTab2, _, cx| this.go_tab_at(1, cx)))
            .on_action(cx.listener(|this, _: &GoTab3, _, cx| this.go_tab_at(2, cx)))
            .on_action(cx.listener(|this, _: &GoTab4, _, cx| this.go_tab_at(3, cx)))
            .on_action(cx.listener(|this, _: &GoTab5, _, cx| this.go_tab_at(4, cx)))
            .on_action(cx.listener(|this, _: &GoTab6, _, cx| this.go_tab_at(5, cx)))
            .on_action(cx.listener(|this, _: &GoTab7, _, cx| this.go_tab_at(6, cx)))
            .on_action(cx.listener(|this, _: &GoTab8, _, cx| this.go_tab_at(7, cx)))
            .on_action(cx.listener(|this, _: &GoTab9, _, cx| this.go_tab_at(8, cx)))
            .on_action(cx.listener(|this, _: &PaletteAccept, _, cx| {
                let pick = this.palette_matches(cx).into_iter().nth(this.palette_sel);
                if let Some((_, it)) = pick {
                    this.palette_run(it.act, cx);
                }
                cx.notify();
            }))
            // A column being dragged is tracked at the root, because the mouse
            // leaves the narrow handle long before the drag is over.
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if this.dragging.is_some() {
                    this.board_drag_to((f32::from(ev.position.x), f32::from(ev.position.y)));
                    cx.notify();
                }
                if let Some((from, was)) = this.panel_drag {
                    let w = was + (f32::from(ev.position.x) - from);
                    this.scale = this.scale.with_panel(Some(w));
                    cx.notify();
                }
                if let Some((tab_id, col, from, was)) = this.resizing {
                    let w = (was + (f32::from(ev.position.x) - from)).clamp(40.0, 900.0);
                    if let Some(tab) = this.tabs.iter_mut().find(|x| x.id == tab_id) {
                        tab.widths.insert(col, w);
                    }
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    if let Some(tab) = this.dragging.take() {
                        if let Some(b) = this.board_mut(tab) {
                            b.drag = None;
                        }
                        cx.notify();
                    }
                    if this.resizing.take().is_some() || this.panel_drag.take().is_some() {
                        this.remember();
                        cx.notify();
                    }
                }),
            )
            .flex()
            .flex_col()
            .size_full()
            .bg(t.base())
            .text_color(t.fg())
            .font_family(SharedString::from(self.font_family.clone()))
            .text_size(ms.heading());

        if let Some(fatal) = self.fatal.clone() {
            return root.child(
                div()
                    .flex()
                    .flex_col()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(div().text_color(t.error()).child(self.tr("ui.no_engine")))
                    .child(div().text_color(t.fg()).child(SharedString::from(fatal)))
                    .child(self.small(
                        self.tr("engine.build_it"),
                        t.muted(),
                    )),
            );
        }

        root.child(
            div()
                .flex()
                .flex_1()
                .w_full()
                .overflow_hidden()
                .child(self.rail_el(cx))
                // FOLDED AWAY, with its grip, when the room is wanted for the
                // result. The rail stays: it is how the panel comes back.
                .children((!self.panel_hidden).then(|| self.panel_el(cx)))
                // The handle between the panel and the work. Its own strip, so
                // a drag never lands on whatever is beneath it; the move and
                // the release are on the ROOT, because the pointer leaves a
                // three-pixel strip immediately and a drag that ended there
                // would be a drag nobody could finish.
                .children((!self.panel_hidden).then(|| {
                    div()
                        .id("panel-grip")
                        .w(px(3.0))
                        .h_full()
                        .flex_none()
                        .bg(t.divider())
                        .hover(|d| d.bg(t.accent()))
                        .cursor_col_resize()
                        .hover(|d| d.bg(t.accent()))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| {
                                // Two clicks puts it back to the width the type
                                // scale gives. A width somebody dragged is a
                                // decision, and this is how the decision is
                                // taken back without hunting for a reset.
                                if ev.click_count >= 2 {
                                    this.scale = this.scale.with_panel(None);
                                    this.panel_drag = None;
                                    this.remember();
                                } else {
                                    this.panel_drag =
                                        Some((f32::from(ev.position.x), this.scale.panel_w()));
                                }
                                cx.notify();
                            }),
                        )
                }))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        // `min_w_0` IS THE OTHER HALF OF `flex_1`, and leaving
                        // it out is why the grid would not scroll sideways.
                        //
                        // A flex item's automatic minimum size is its CONTENT,
                        // so this pane refused to shrink below the width of
                        // the widest grid in it: the row overflowed, the pane
                        // grew to the content, and the scroller inside it had
                        // nothing left over to scroll. The columns past the
                        // edge were clipped by the WINDOW, and gpui's own
                        // scroll_max stayed zero, so the wheel and the bar
                        // were both dead.
                        //
                        // The same companion `min_h_0` already has on every
                        // vertical flex child here. Said at length because the
                        // symptom — content visibly cut off — looks like a
                        // clipping bug and is a sizing one.
                        .min_w_0()
                        .h_full()
                        .child(self.tabs_el(cx))
                        .child(
                            div()
                                .flex_1()
                                // `min_h_0` for the same reason as `min_w_0`,
                                // on the other axis: this is the item of a
                                // COLUMN, so its automatic minimum is the
                                // height of everything in the result, and
                                // without saying otherwise the pane grows past
                                // the window instead of the result scrolling
                                // inside it.
                                .min_h_0()
                                .min_w_0()
                                .overflow_hidden()
                                .child(self.result_el(cx)),
                        ),
                ),
        )
        .child(self.bottom_el(cx))
        .children(self.busy_el(cx))
        .children(self.ddl_el(cx))
        .children(self.toasts_el(cx))
        // A click ANYWHERE ELSE closes the menu. The menu itself `occlude`s, so
        // this never fires for a click on one of its own lines — without that,
        // choosing an item would close the menu before the item ran.
        .when(self.menu.is_some(), |d| {
            d.on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.menu = None;
                    cx.notify();
                }),
            )
        })
        .children(self.menu_el(cx))
        .children(self.palette_el(cx))
    }
}

/// Put a scroller where a pointer at `y` says, treating the bar as a map of
/// the whole content.
///
/// The same arithmetic as the grid's sideways drag — `hbar_offset` has no axis
/// either — and the same reason it is a function: drawing the bar from one
/// number and dragging it from another is how a thumb ends up somewhere the
/// content is not.
fn jump_y(handle: &gpui::ScrollHandle, y: f32, top: f32, track: f32, total: f32, max: f32) {
    let to = crate::workspace::hbar_offset(y, top, track, total, max);
    handle.set_offset(gpui::point(handle.offset().x, px(to)));
}
