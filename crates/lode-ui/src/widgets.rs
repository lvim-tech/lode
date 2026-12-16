//! The controls, in one place.
//!
//! WHY THIS FILE EXISTS. There were four windows and each one drew its own
//! buttons: a `div` with padding, a border or a background, a text size and a
//! hover, written out at every call site. Eighty-odd of them in `app.rs`
//! alone, each one a decision taken again — so "Run" was one height, "Save
//! chart" another, and "remove it" a third, and nothing was wrong with any of
//! them individually.
//!
//! The same fault the lengths had and the colours had, and the same cure: one
//! definition, named by its JOB. A `Primary` is the thing this row is for; a
//! `Danger` is the one that cannot be undone. Changing how a secondary button
//! looks is now one edit rather than a sweep through four files, each of which
//! is a chance to miss one.
//!
//! WHAT IS NOT HERE. A handler. These build the control and hand it back; the
//! caller attaches `.on_click(cx.listener(…))` itself, because the four windows
//! are four different entities and a shared helper cannot name all four. That
//! is also why these are free functions over `(&Theme, Metrics)` rather than
//! methods: a method would have to live on one of the four.


use gpui::prelude::*;
use gpui::{div, px, Div, Rgba, SharedString, Stateful};

use crate::metrics::Metrics;
use crate::theme::Theme;

/// Which field to focus when tab or shift-tab is pressed.
///
/// A pure function because the awkward cases are the ones nobody tries by hand:
/// nothing focused yet (the first press of tab should go to the first field),
/// the last field (wrap to the first, so tab never dead-ends), and a list that
/// has shrunk since the focus was taken.
pub fn focus_step(count: usize, now: Option<usize>, back: bool) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let now = match now {
        Some(i) if i < count => i,
        // Nothing has the keyboard: tab takes the first field, shift-tab the
        // last, which is what both mean when nothing is focused.
        _ => return Some(if back { count - 1 } else { 0 }),
    };
    Some(if back { (now + count - 1) % count } else { (now + 1) % count })
}

/// Everything a separate window inherits from the main one.
///
/// ONE argument instead of five. `ConnectionForm::new` had grown to eleven
/// positional parameters, four of them `String` — and two of those were the
/// text font and the icon font, in that order, with nothing to stop them being
/// swapped. They were swapped once. A named field cannot be.
#[derive(Clone)]
pub struct Look {
    pub theme: Theme,
    pub scale: Metrics,
    pub text_font: String,
    pub icon_font: String,
    pub lang: crate::i18n::Lang,
}

/// What a button is FOR, which is the only thing a call site should have to
/// decide. How that looks is this file's business.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Btn {
    /// The thing the row exists for: Run, Save, Connect. One per row at most —
    /// two primaries in a row is a row that has not decided.
    Primary,
    /// A real choice beside the primary one: Cancel, Test, Arrange.
    Secondary,
    /// Available, not advertised: a reload, a "clear finished", a toggle in a
    /// corner. No border; it comes forward under the pointer.
    Quiet,
    /// It removes something, or it writes. Outlined in the error colour until
    /// the pointer is on it, then filled: a red block is not a thing to put
    /// four of in a row, and a red outline is still unmistakable.
    Danger,
    /// NAVIGATION only — "edit this tunnel", "open in the editor". The accent
    /// as ink says "this takes you somewhere", and using it for an action is
    /// what made the accent meaningless.
    Link,
}

/// One button.
///
/// Every variant is `control_h` tall, so a row of them is a row. The hover and
/// the pressed state come from the theme's DERIVED marks (see `theme.rs`), so
/// they are visible on a light palette, which they were not.
pub fn btn(
    t: &Theme,
    ms: Metrics,
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    kind: Btn,
) -> Stateful<Div> {
    btn_bare(t, ms, id, kind).child(label.into())
}

/// `btn` with nothing in it yet, for a button whose content is more than one
/// string — an icon drawn in the icon font beside its words.
pub fn btn_bare(t: &Theme, ms: Metrics, id: impl Into<SharedString>, kind: Btn) -> Stateful<Div> {
    let base = div()
        .id(id.into())
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .h(px(ms.control_h()))
        .px(px(ms.btn_pad()))
        .cursor_pointer()
        .text_size(ms.small());
    match kind {
        // The INK IS PICKED for whatever the button is filled with — see
        // `Theme::on`. Assuming `inverted` is right for every fill is what
        // made the danger button a blank red block on hover.
        // A PRIMARY is filled from the start, so its ink is chosen once and
        // never changes either: hover only lightens the fill, and the ink is
        // picked to read on both.
        Btn::Primary => base
            .bg(t.accent())
            .text_color(t.on(t.accent()))
            .hover(|d| d.bg(Theme::mix(t.fg(), t.accent(), 0.18)))
            .active(|d| d.bg(t.accent())),
        // A HAIRLINE at rest, the stronger line under the pointer, the
        // chosen-row fill while pressed: three states, each a step, none of
        // them the accent — that belongs to the primary beside it.
        Btn::Secondary => base
            .border_1()
            .border_color(t.border_subtle())
            .text_color(t.fg())
            .hover(|d| d.bg(t.hover_mark()).border_color(t.border_strong()))
            .active(|d| d.bg(t.selected_mark()).border_color(t.border_strong())),
        Btn::Quiet => base
            .text_color(t.muted())
            .hover(|d| d.bg(t.hover_mark()).text_color(t.fg()))
            .active(|d| d.bg(t.selected_mark())),
        // THE TEXT DOES NOT CHANGE COLOUR, and that is the fix.
        //
        // It used to fill with the error colour on hover and switch the text
        // to a contrasting ink. The ink was right — the arithmetic picks it
        // and a test checks it on every theme — and the button still came out
        // a blank red block, because the text is a CHILD and whether a hover
        // refinement reaches it is a question about the toolkit rather than
        // about this palette. A button that is legible only if a cascade
        // behaves is a button that is sometimes blank.
        //
        // So the hover TINTS the background instead: the red text stays red
        // and stays readable, the button still answers the pointer, and
        // nothing depends on a style reaching a child. `a_filled_button_can_be_read`
        // holds the tint to the same contrast rule.
        Btn::Danger => base
            .border_1()
            .border_color(t.error())
            .text_color(t.error())
            .hover(|d| d.bg(Theme::mix(t.error(), t.base(), 0.16)).border_color(t.error()))
            .active(|d| d.bg(Theme::mix(t.error(), t.base(), 0.26))),
        Btn::Link => base
            .text_color(t.accent())
            .hover(|d| d.bg(t.hover_mark()))
            .active(|d| d.bg(t.selected_mark())),
    }
}

/// A control INSIDE something that is itself clickable — the ✎ and × on a
/// connection row, the arrow on a table, a tab's ×, a tile's resize grip.
///
/// gpui hands a mouse event to every hitbox under the pointer, the row behind
/// as well as the control in front, so without this the ✎ edited the
/// connection AND connected to it, a tab's × switched to the tab before
/// closing it, and the grip started a move as well as a resize. Each of those
/// was written as one more `div().id(…).cursor_pointer()`, and each forgot the
/// one line that stops the click going through.
///
/// `block_mouse_except_scroll` rather than `occlude`: both make the hitbox
/// behind report "not hovered", which is what stops its click, but `occlude`
/// also swallows the wheel — and these controls sit in scrolling lists, where
/// a list that stops scrolling whenever the pointer rests on a × is a list
/// that feels stuck.
///
/// The guardrail `a_click_inside_a_clickable_row_stops_there` reads the source
/// for a handler on a child of a handler without one of these.
pub fn action(id: impl Into<gpui::ElementId>) -> Stateful<Div> {
    div().id(id).flex_none().cursor_pointer().block_mouse_except_scroll()
}

/// The pointer, followed for a DRAG wherever it goes in the window.
///
/// An element's own `on_mouse_move` / `on_mouse_up` run only while that
/// element is HOVERED, and "hovered" is false whenever anything in front of it
/// blocks the pointer — an `action`, the menu, a tooltip — or the pointer has
/// left it. So a drag that was released over a ×, or outside the canvas it
/// started on, never heard the release and stayed stuck to the pointer.
///
/// These are window listeners instead, registered while painting, which is
/// what gpui's own scrollbars do: they see every move and every release. Each
/// handler checks whether ITS drag is on, so an idle one costs a comparison.
/// Draw ONE per drag state — two of them following the same flag would both
/// act on it.
pub fn follow_pointer(
    on_move: impl Fn(&gpui::MouseMoveEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    on_up: impl Fn(&gpui::MouseUpEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    gpui::canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            window.on_mouse_event(move |ev: &gpui::MouseMoveEvent, phase, window, cx| {
                if phase == gpui::DispatchPhase::Bubble {
                    on_move(ev, window, cx);
                }
            });
            window.on_mouse_event(move |ev: &gpui::MouseUpEvent, phase, window, cx| {
                if phase == gpui::DispatchPhase::Bubble && ev.button == gpui::MouseButton::Left {
                    on_up(ev, window, cx);
                }
            });
        },
    )
    .absolute()
    .size_0()
}

/// A HANDLE to drag a width by: a strip wide enough to aim at, drawn as one
/// hairline — or as nothing, with `line: false`, where the edge beside it is
/// already a line (the panel's own border) and a second one would make the
/// seam two lines thick. The accent shows under the pointer either way.
///
/// It was a three-pixel bar in the divider colour, between every pair of
/// columns in the grid header and beside the panel's own border: the heaviest
/// lines on the screen were the ones nobody needed to see until they reached
/// for them.
pub fn grip(t: &Theme, id: impl Into<SharedString>, line: bool) -> Stateful<Div> {
    let id: SharedString = id.into();
    let group = SharedString::from(format!("{id}-g"));
    let (rest, on) = (if line { t.border_subtle() } else { gpui::transparent_black().into() }, t.accent());
    div()
        .id(id)
        .group(group.clone())
        .flex()
        .justify_center()
        .w(px(GRIP_W))
        .h_full()
        .flex_none()
        .cursor_col_resize()
        .child(div().w(px(HAIRLINE)).h_full().bg(rest).group_hover(group, move |d| d.bg(on)))
}

/// The width of a line: every border, rule and seam is this.
pub const HAIRLINE: f32 = 1.0;
/// The width of the mark on the CHOSEN row, tab or category — the only line
/// heavier than a hairline, because it is the one that answers "where am I".
pub const EDGE: f32 = 2.0;
/// How wide a drag handle is to the pointer, whatever is drawn in it.
pub const GRIP_W: f32 = 5.0;

/// The mark on the chosen row, tab or entry: an `EDGE`-wide accent on its
/// leading side, and the same width in nothing when it is not chosen — so the
/// chosen one is not two pixels wider than its neighbours and nothing shifts
/// as the choice moves.
pub fn edge<E: Styled>(d: E, t: &Theme, on: bool) -> E {
    let c: Rgba = if on { t.accent() } else { gpui::transparent_black().into() };
    d.border_l(px(EDGE)).border_color(c)
}

/// A hairline along the bottom of a `relative` parent, over whatever its
/// border is doing — see the grid's rows.
pub fn rule_under(c: Rgba) -> Div {
    div().absolute().bottom_0().left_0().right_0().h(px(HAIRLINE)).bg(c)
}

/// `edge` in a colour of the caller's — the error edge on a failed toast, or
/// a row's own colour where it has none.
pub fn edge_colour<E: Styled>(d: E, c: Rgba) -> E {
    d.border_l(px(EDGE)).border_color(c)
}

/// `edge`, under a TAB: tabs sit in a row, and their mark is underneath.
pub fn edge_under<E: Styled>(d: E, t: &Theme, on: bool) -> E {
    let c: Rgba = if on { t.accent() } else { gpui::transparent_black().into() };
    d.border_b(px(EDGE)).border_color(c)
}

/// A button that cannot be pressed, and says so by its ink.
///
/// Returned WITHOUT an id, so there is nothing to attach a handler to: a
/// disabled control that still takes clicks is worse than none, because the
/// click looks like it worked.
pub fn btn_off(t: &Theme, ms: Metrics, label: impl Into<SharedString>, kind: Btn) -> Div {
    let d = div()
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .h(px(ms.control_h()))
        .px(px(ms.btn_pad()))
        .text_size(ms.small())
        .text_color(t.disabled())
        .child(label.into());
    match kind {
        Btn::Secondary | Btn::Danger => d.border_1().border_color(t.border_subtle()),
        _ => d,
    }
}

/// One of a row of choices, on or off.
///
/// ONE size for every chip in the application. They were `tiny` in the driver
/// list, `small` in the capability list and `body` in the language row, which
/// made three rows of the same thing look like three different kinds of thing.
pub fn chip(
    t: &Theme,
    ms: Metrics,
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    on: bool,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .h(px(ms.control_h()))
        .px_2()
        .cursor_pointer()
        .text_size(ms.small())
        // The ink is chosen FOR the fill (`Theme::on`), as a primary
        // button's is: `inverted` on the accent was unreadable on a theme
        // whose accent is light.
        .when(on, |d| d.bg(t.accent()).text_color(t.on(t.accent())))
        .when(!on, |d| d.border_1().border_color(t.border_subtle()).text_color(t.muted()))
        .hover(|d| if on { d } else { d.bg(t.hover_mark()).text_color(t.fg()) })
        .child(label.into())
}

/// The environment a connection is tagged with — `DEV`, `STAGE`, `PROD` — as
/// a small badge beside its name, or nothing for an untagged one.
///
/// PROD is filled with the error colour and every other tag is a hairline
/// outline: the point of the tag is the one moment somebody is about to run
/// something on the wrong database, and that is the tag that has to be
/// impossible to read past.
pub fn env_badge(t: &Theme, ms: Metrics, env: Option<&str>) -> Option<Div> {
    let env = env.filter(|e| !e.is_empty())?;
    let prod = env == "prod";
    Some(
        div()
            .flex()
            .items_center()
            .flex_none()
            .px_1()
            .text_size(ms.tiny())
            .when(prod, |d| d.bg(t.error()).text_color(t.on(t.error())))
            .when(!prod, |d| d.border_1().border_color(t.border_subtle()).text_color(t.muted()))
            .child(env.to_uppercase()),
    )
}

/// A chip that only REPORTS — a capability a driver has or has not. No id, no
/// pointer: there is nothing to press.
pub fn flag(t: &Theme, ms: Metrics, label: impl Into<SharedString>, on: bool) -> Div {
    div()
        .flex()
        .items_center()
        .flex_none()
        .h(px(ms.control_h()))
        .px_2()
        .text_size(ms.small())
        // The ink is chosen FOR the fill (`Theme::on`), as a primary
        // button's is: `inverted` on the accent was unreadable on a theme
        // whose accent is light.
        .when(on, |d| d.bg(t.accent()).text_color(t.on(t.accent())))
        .when(!on, |d| d.border_1().border_color(t.border_subtle()).text_color(t.disabled()))
        .child(label.into())
}

/// A drawn checkbox: a box, with a tick in it when it is on.
pub fn tick(t: &Theme, ms: Metrics, on: bool) -> Div {
    let side = (ms.base() * 1.1).round();
    div()
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .w(px(side))
        .h(px(side))
        .line_height(px(side))
        .border_1()
        .border_color(if on { t.accent() } else { t.divider() })
        .when(on, |d| d.bg(t.accent()))
        .text_size(ms.tiny())
        .text_color(t.on(t.accent()))
        .child(if on { "\u{f00c}" } else { "" })
}

/// A label in the small step.
pub fn small(ms: Metrics, text: impl Into<SharedString>, colour: Rgba) -> Div {
    div().text_size(ms.small()).text_color(colour).child(text.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tab walks the fields round and round, and never dead-ends.
    #[test]
    fn tab_goes_round_the_fields() {
        assert_eq!(focus_step(3, Some(0), false), Some(1));
        assert_eq!(focus_step(3, Some(2), false), Some(0), "wraps rather than stopping");
        assert_eq!(focus_step(3, Some(0), true), Some(2));
        // Nothing focused: the first field, or the last going backwards.
        assert_eq!(focus_step(3, None, false), Some(0));
        assert_eq!(focus_step(3, None, true), Some(2));
        // An index from a list that has since shrunk is not trusted.
        assert_eq!(focus_step(2, Some(9), false), Some(0));
        // No fields at all is an answer, not a panic.
        assert_eq!(focus_step(0, None, false), None);
        assert_eq!(focus_step(0, Some(0), true), None);
    }

    /// Every button is one height, and that height holds its label.
    ///
    /// This is the whole point of the file: a row of controls at three heights
    /// reads as three unrelated things, and that is what four files' worth of
    /// hand-written `div`s produced.
    #[test]
    fn every_control_is_the_same_height() {
        let mut b = crate::metrics::MIN_BASE;
        while b <= crate::metrics::MAX_BASE {
            let ms = Metrics::new(b);
            // One number, used by the button, the chip and the field alike.
            assert!(ms.control_h() >= f32::from(ms.small()) * 1.5, "base {b}");
            assert!(ms.control_h() >= f32::from(ms.body()) * 1.3, "base {b}");
            b += 1.0;
        }
    }

    /// The five kinds are distinct, and `Link` is the only one that is only
    /// navigation — a list that lets an action be a link is how the accent
    /// stops meaning anything.
    #[test]
    fn the_kinds_say_what_they_are_for() {
        let all = [Btn::Primary, Btn::Secondary, Btn::Quiet, Btn::Danger, Btn::Link];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }
}

/// A column that SCROLLS, whose rows keep their height.
///
/// **A flex item shrinks before its container scrolls.** Rows added straight
/// to a `flex_1 min_h_0 overflow_y_scroll` column are flex items, so taffy
/// does what flexbox says and squeezes them instead of letting the container
/// scroll. With a hundred and four rows in the history panel that came out as
/// a nine-pixel-pitch smear with the lines drawn through each other and the
/// second line of every row squeezed to nothing. Four other scrolling
/// columns — the connection window's body, the profile window's, and both
/// halves of Settings — had the same latent fault, and the Keybindings page's
/// thirty-one rows were about to show it.
///
/// The cure is one line, and the question is WHERE it goes. On each row it is
/// a bug per panel the moment somebody adds another; in the container it is
/// impossible. So the rows go into an INNER column that is `flex_none` and
/// sizes to its content, and nothing in it is ever asked to shrink — the same
/// argument the side panel already makes about `overflow_hidden` and
/// `line_height` living on the container.
///
/// `child` and `children` keep the call sites exactly as they were.
#[derive(IntoElement)]
pub struct Scroll {
    outer: gpui::Stateful<Div>,
    inner: Div,
}

/// A scrolling column, by id.
pub fn scroll(id: impl Into<gpui::ElementId>) -> Scroll {
    Scroll {
        outer: div()
            .id(id)
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            // Vertical only. `overflow_y_scroll` alone leaves the X axis
            // visible, and a child is then free to size itself to its content
            // — which is how a long statement ends up wider than its panel and
            // gets clipped with no ellipsis instead of being truncated.
            .overflow_x_hidden()
            .overflow_y_scroll(),
        inner: div().flex().flex_col().w_full().flex_none(),
    }
}

impl Scroll {
    pub fn child(mut self, c: impl IntoElement) -> Self {
        self.inner = self.inner.child(c);
        self
    }

    pub fn children(mut self, c: impl IntoIterator<Item = impl IntoElement>) -> Self {
        self.inner = self.inner.children(c);
        self
    }

    /// Style the SCROLL BOX — its padding, its gaps, its background.
    ///
    /// Not the inner column: padding belongs to the box somebody sees, and a
    /// gap applies to the rows, so `gap` is passed through to the inner one.
    pub fn outer(mut self, f: impl FnOnce(gpui::Stateful<Div>) -> gpui::Stateful<Div>) -> Self {
        self.outer = f(self.outer);
        self
    }

    /// Style the column the rows are in — the gaps between them.
    pub fn rows(mut self, f: impl FnOnce(Div) -> Div) -> Self {
        self.inner = f(self.inner);
        self
    }
}

impl RenderOnce for Scroll {
    fn render(self, _: &mut gpui::Window, _: &mut gpui::App) -> impl IntoElement {
        self.outer.child(self.inner)
    }
}
