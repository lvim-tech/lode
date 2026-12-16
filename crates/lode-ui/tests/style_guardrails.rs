//! Three rules about this client's style, enforced by reading its own source.
//!
//! Both of them have been broken before, in the same way: a number or a colour
//! written at the point of use, correct on the machine it was written on, and
//! then left behind when the thing it was derived from moved. Eighty-seven text
//! sizes were literals once; the status bar was `px(22.0)` and clipped its own
//! descenders at the large text size somebody picks *because* they could not
//! read it.
//!
//! A test rather than a note in a comment, because the note was there.
//!
//! Where the line is:
//!
//!   * A LENGTH is derived from the type scale (`metrics.rs`). The exceptions
//!     are hairlines — a border, a grip, a rule — which are 1, 2 or 3 physical
//!     pixels and do not grow with the text, because a 3 px line at a base of
//!     24 is not a line, it is a bar.
//!   * A COLOUR comes from the theme (`theme.rs`), which reads the editor's own
//!     palette. A literal `rgb(…)` is a colour that does not change when the
//!     theme does, which is the one thing this client must never have.
//!   * A SCROLLING COLUMN is built by `widgets::scroll`. A flex item shrinks
//!     before its container scrolls, so rows added straight to an
//!     `overflow_y_scroll` column get squeezed instead — which is how a
//!     hundred and four history rows came out as a nine-pixel smear with the
//!     lines drawn through each other.
//!
//! `metrics.rs` and `theme.rs` are where the derivation LIVES, so they are not
//! walked.

use std::path::{Path, PathBuf};

/// The files that draw. Everything here is a view, and a view may not invent a
/// length or a colour.
const DRAWING: [&str; 7] = [
    "app.rs",
    "form.rs",
    "settings.rs",
    "profile.rs",
    "tip.rs",
    "board.rs",
    "export.rs",
];

/// A length that is allowed to be written out: a hairline, or nothing at all.
///
/// `0` is "no padding", and the rest are physical lines. Anything else is a
/// measurement, and a measurement belongs in `metrics.rs`.
const HAIRLINES: [f32; 4] = [0.0, 1.0, 2.0, 3.0];

fn src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

/// Every `px(<literal>)` in a file, with its line number — ignoring the ones
/// that are hairlines.
fn stray_lengths(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        // A comment explaining a number is not a number.
        if line.trim_start().starts_with("//") {
            continue;
        }
        let mut rest = line;
        while let Some(at) = rest.find("px(") {
            let after = &rest[at + 3..];
            let arg: String = after.chars().take_while(|c| *c != ')').collect();
            let whole = format!("px({arg})");
            rest = &after[arg.len().min(after.len())..];
            let trimmed = arg.trim();
            // `px(something)` — a call, a field, a variable: fine, it came from
            // somewhere that can be changed in one place.
            if !trimmed.starts_with(|c: char| c.is_ascii_digit()) {
                continue;
            }
            // A bare number, read as one. A compound expression that merely
            // STARTS with a digit (`16.0 + depth * 14.0`) is not a hairline
            // however small its first term is.
            if let Ok(v) = trimmed.parse::<f32>() {
                if HAIRLINES.contains(&v) {
                    continue;
                }
            }
            out.push((n + 1, whole));
        }
    }
    out
}

fn stray_colours(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        for pat in ["rgb(", "rgba(", "hsla(", "hsl("] {
            if let Some(at) = line.find(pat) {
                // `gpui::rgb` in a theme fallback is the theme's business, and
                // the theme is not walked — so anything found here is a view.
                out.push((n + 1, line[at..].chars().take(32).collect()));
            }
        }
    }
    out
}

/// A length written at the point of use is a length that stops following the
/// type scale.
#[test]
fn no_view_invents_a_length() {
    let mut bad = Vec::new();
    for name in DRAWING {
        let path = src_dir().join(name);
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        for (line, what) in stray_lengths(&text) {
            bad.push(format!("{name}:{line}  {what}"));
        }
    }
    assert!(
        bad.is_empty(),
        "{} length(s) written out instead of derived from `metrics.rs`.\n\
         Hairlines (0, 1, 2, 3) are allowed — a border does not grow with the text.\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// A colour written at the point of use is a colour the theme cannot reach.
#[test]
fn no_view_invents_a_colour() {
    let mut bad = Vec::new();
    for name in DRAWING {
        let path = src_dir().join(name);
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        for (line, what) in stray_colours(&text) {
            bad.push(format!("{name}:{line}  {what}"));
        }
    }
    assert!(
        bad.is_empty(),
        "{} colour(s) written out instead of taken from `theme.rs`:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// The walker itself, against text whose answer is known — otherwise a test
/// that passes because it found nothing looks the same as one that works.
#[test]
fn the_walker_can_tell_a_measurement_from_a_hairline() {
    let sample = "\
        let a = px(22.0);\n\
        let b = px(1.0);\n\
        let c = px(ms.status_h());\n\
        // px(99.0) in a comment is prose\n\
        let d = px(0.);\n\
        let e = px(3.0);\n\
        let f = px(10.0);\n\
        let g = rgb(0x112233);\n";
    let lens = stray_lengths(sample);
    assert_eq!(
        lens.iter().map(|(_, w)| w.as_str()).collect::<Vec<_>>(),
        vec!["px(22.0)", "px(10.0)"],
        "{lens:?}"
    );
    assert_eq!(stray_colours(sample).len(), 1);
}

/// A separate window must not READ the workspace while it draws.
///
/// `App::open_window` draws the new window once before it returns, and the three
/// windows are opened from listeners — so that first draw happens while the
/// workspace is still inside its own update, and reading an entity that is being
/// updated is a panic in gpui. The symptom was not subtle and was invisible
/// here: pressing the gear closed the whole application.
///
/// Updating it is fine, and is how every one of these windows acts: a listener
/// runs after the draw, not during it. What is forbidden is a READ — `upgrade()`
/// followed by `read`.
#[test]
fn a_window_does_not_read_the_workspace() {
    const WINDOWS: [&str; 3] = ["settings.rs", "form.rs", "profile.rs"];
    let mut bad = Vec::new();
    for name in WINDOWS {
        let Ok(text) = std::fs::read_to_string(src_dir().join(name)) else { continue };
        for (n, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            // `self.workspace.upgrade()` is only ever wanted so something can be
            // read off it; the update path does not need it.
            if line.contains("workspace.upgrade()") {
                bad.push(format!("{name}:{}  {}", n + 1, line.trim()));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} place(s) reading the workspace from a window. `open_window` draws \
         before it returns, so a read during that draw is a panic — hand the \
         state over and push it again when it changes (see settings::Appearance):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// A column that scrolls must be built by `widgets::scroll`.
///
/// **A flex item shrinks before its container scrolls.** Five columns in this
/// client were `flex_1 min_h_0 overflow_y_scroll` with their rows added
/// straight in, which is a flex container full of flex items: taffy did what
/// flexbox says and squeezed every row rather than letting the box scroll. It
/// showed first in the history panel, where a hundred and four rows came out
/// at a nine-pixel pitch with the lines drawn through each other; the
/// Keybindings page's thirty-one rows were next.
///
/// `widgets::scroll` puts the rows in an inner column that sizes to its
/// content, so nothing in it is ever asked to shrink. This test is what stops
/// the next scrolling column being written the old way — the comment that said
/// so was already there, on the container, about a different rule.
#[test]
fn a_scrolling_column_comes_from_the_helper() {
    let mut stray: Vec<String> = Vec::new();
    for f in DRAWING {
        let path = src_dir().join(f);
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let lines: Vec<&str> = text.lines().collect();
        for (n, line) in lines.iter().enumerate() {
            let t = line.trim_start();
            if t.starts_with("//") || !t.contains("overflow_y_scroll()") {
                continue;
            }
            // Is it a flex COLUMN? That is the shape with the fault: rows
            // stacked along the axis the container is constrained on.
            //
            // `overflow_scroll()` — both axes — is left alone deliberately.
            // In this client it is never a list of rows: it is the schema's
            // CREATE statement on one nowrap line and the diagram's canvas,
            // each a single self-sized child that has to be reachable in x as
            // well, which the helper (y only, x hidden) would take away.
            //
            // The chain is read backwards to the statement it belongs to:
            // `.flex_col()` and `.overflow_y_scroll()` are rarely on one line.
            let mut chain = String::new();
            for back in (0..=n).rev() {
                let l = lines[back].trim();
                chain.push_str(l);
                // The end of the PREVIOUS statement: stop before it.
                if back < n && (l.ends_with(';') || l.ends_with('{')) {
                    break;
                }
                if n - back > 20 {
                    break;
                }
            }
            if chain.contains(".flex_col()") {
                stray.push(format!("{f}:{}  {}", n + 1, t.chars().take(60).collect::<String>()));
            }
        }
    }
    assert!(
        stray.is_empty(),
        "{} scrolling column(s) built by hand instead of with `widgets::scroll`.\n\
         A flex item shrinks before its container scrolls, so the rows will be squeezed \
         rather than scrolled:\n  {}",
        stray.len(),
        stray.join("\n  ")
    );
}

// ── a click on a child does not also land on its parent ──────────────────────

/// The source with everything that is not code — comments, strings, char
/// literals — blanked to spaces, so a `(` in `"(x)"` is not a bracket and the
/// line numbers still line up.
fn code_only(text: &str) -> Vec<u8> {
    let b = text.as_bytes();
    let mut out = b.to_vec();
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        for c in out.iter_mut().take(to.min(b.len())).skip(from) {
            if *c != b'\n' {
                *c = b' ';
            }
        }
    };
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            let end = b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |k| i + k);
            blank(&mut out, i, end);
            i = end;
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let end = text[i + 2..].find("*/").map_or(b.len(), |k| i + 2 + k + 2);
            blank(&mut out, i, end);
            i = end;
            continue;
        }
        // A raw string: `r"…"` or `r#"…"#`. Nothing in it is an escape.
        if c == b'r' && (b.get(i + 1) == Some(&b'"') || b.get(i + 1) == Some(&b'#'))
            && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'))
        {
            let hashes = b[i + 1..].iter().take_while(|&&c| c == b'#').count();
            if b.get(i + 1 + hashes) == Some(&b'"') {
                let close = format!("\"{}", "#".repeat(hashes));
                let from = i + 2 + hashes;
                let end = text[from..].find(&close).map_or(b.len(), |k| from + k + close.len());
                blank(&mut out, i, end);
                i = end;
                continue;
            }
        }
        if c == b'"' {
            let mut j = i + 1;
            while j < b.len() && b[j] != b'"' {
                j += if b[j] == b'\\' { 2 } else { 1 };
            }
            blank(&mut out, i, j + 1);
            i = j + 1;
            continue;
        }
        // A char literal closes within a few bytes; a lifetime does not.
        // `'\''` closes after its escape, `'│'` after its UTF-8 bytes.
        if c == b'\'' {
            let next = b.get(i + 1).copied().unwrap_or(0);
            let close = if next == b'\\' {
                (3..=10).find(|k| b.get(i + k) == Some(&b'\''))
            } else if next >= 0x80 {
                (2..=5).find(|k| b.get(i + k) == Some(&b'\''))
            } else {
                (b.get(i + 2) == Some(&b'\'')).then_some(2)
            };
            if let Some(k) = close {
                blank(&mut out, i, i + k + 1);
                i += k + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// One element in a builder chain, as far as text can tell: the methods called
/// on it, and the elements handed to its `.child(…)` / `.children(…)`.
#[derive(Default, Debug)]
struct Element {
    calls: Vec<String>,
    /// The line of its first click or press handler, if it has one.
    handler_line: Option<usize>,
    children: Vec<Element>,
}

/// Calls whose closure is the SAME element under a condition — `when(c, |d|
/// d.on_click(…))` puts a handler on `d`, which is the element the chain is
/// building — rather than a new one.
const SAME_ELEMENT: [&str; 6] = ["when", "when_some", "when_none", "map", "then", "then_some"];

/// The handlers whose click a parent must not also receive.
const HANDLERS: [&str; 3] = ["on_click", "on_mouse_down", "on_mouse_up"];

/// What stops a click at the child: either of gpui's two blocking hitboxes, or
/// the helpers that apply one.
const BLOCKERS: [&str; 5] = ["occlude", "block_mouse_except_scroll", "action", "row_action", "hover_action"];

/// Read one bracketed group (or the whole file, at depth 0) as a list of
/// elements: one per `,` / `;` separated piece.
///
/// A BLOCK is where this has to be careful. Its statements are not the element
/// the block is inside of — only its last expression, the value, is — so the
/// statements go to `roots` and are walked on their own. And the body of an
/// item (`fn`, `impl`, `mod`) is not part of any element at all.
fn read_group(code: &[u8], i: &mut usize, line: &mut usize, roots: &mut Vec<Element>) -> Vec<Element> {
    let mut out = Vec::new();
    let mut cur = Element::default();
    let mut item = false;
    let mut word = String::new();
    while *i < code.len() {
        let c = code[*i];
        *i += 1;
        if c.is_ascii_alphanumeric() || c == b'_' {
            word.push(c as char);
            continue;
        }
        let name = std::mem::take(&mut word);
        if matches!(name.as_str(), "fn" | "impl" | "mod" | "trait") {
            item = true;
        }
        match c {
            b'\n' => *line += 1,
            b'(' | b'[' | b'{' => {
                let at = *line;
                let mut inner = read_group(code, i, line, roots);
                if c == b'{' && item {
                    roots.extend(inner);
                    roots.push(std::mem::take(&mut cur));
                    item = false;
                    continue;
                }
                if c == b'{' {
                    // Every statement but the value stands on its own.
                    let tail = inner.pop();
                    roots.extend(inner);
                    inner = tail.into_iter().collect();
                }
                // Only a `(` straight after a name is a call; a block or an
                // array is part of whatever it sits in.
                let name = if c == b'(' { name } else { String::new() };
                if name == "child" || name == "children" {
                    cur.children.extend(inner);
                } else if name.is_empty() || SAME_ELEMENT.contains(&name.as_str()) {
                    for e in inner {
                        if cur.handler_line.is_none() {
                            cur.handler_line = e.handler_line;
                        }
                        cur.calls.extend(e.calls);
                        cur.children.extend(e.children);
                    }
                } else {
                    if HANDLERS.contains(&name.as_str()) && cur.handler_line.is_none() {
                        cur.handler_line = Some(at);
                    }
                    cur.calls.push(name);
                }
            }
            b')' | b']' | b'}' => break,
            b',' | b';' => {
                out.push(std::mem::take(&mut cur));
                item = false;
            }
            _ => {}
        }
    }
    out.push(cur);
    out
}

/// Every element with a handler that sits, at any depth, inside an element
/// that has one too, and does not stop the click itself.
fn leaking_clicks(text: &str) -> Vec<usize> {
    fn walk(e: &Element, inside: bool, out: &mut Vec<usize>) {
        let blocks = e.calls.iter().any(|c| BLOCKERS.contains(&c.as_str()));
        if let Some(line) = e.handler_line {
            if inside && !blocks {
                out.push(line);
            }
        }
        // A blocking child shields its whole subtree from the parent: the
        // hitbox in front is the one that stops the pointer.
        //
        // So under a blocking element, only its OWN handler makes its children
        // "inside a clickable"; under one that does not block, the parent's
        // handler reaches through it as well.
        let inside = if blocks { e.handler_line.is_some() } else { inside || e.handler_line.is_some() };
        for c in &e.children {
            walk(c, inside, out);
        }
    }
    let code = code_only(text);
    let (mut i, mut line) = (0, 1);
    let mut roots = Vec::new();
    while i < code.len() {
        let top = read_group(&code, &mut i, &mut line, &mut roots);
        roots.extend(top);
    }
    let mut out = Vec::new();
    for e in &roots {
        walk(e, false, &mut out);
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// A control inside a clickable row stops the click.
///
/// gpui dispatches a mouse event to EVERY hitbox under the pointer, child and
/// parent alike, so a ✎ on a connection row edited the connection and then
/// connected to it as well, the arrow on a table opened a tab, a tab's ×
/// switched to the tab first, and the resize grip on a tile also started
/// moving it. Each was its own bug report and each had the same cause: the
/// child did not block the hitbox behind it.
///
/// `widgets::action` is the in-row control that always does. This test is what
/// stops the next one being written without it.
#[test]
fn a_click_inside_a_clickable_row_stops_there() {
    let mut bad = Vec::new();
    for name in DRAWING.iter().chain(["widgets.rs", "menu.rs"].iter()) {
        let Ok(text) = std::fs::read_to_string(src_dir().join(name)) else { continue };
        let lines: Vec<&str> = text.lines().collect();
        for line in leaking_clicks(&text) {
            // A parent whose handler is MEANT to see every press — the root
            // closing an open menu — is said so beside the child, in words.
            let said = (line.saturating_sub(4)..line).any(|k| {
                lines.get(k).is_some_and(|l| l.trim_start().starts_with("// click-through:"))
            });
            if said {
                continue;
            }
            let shown = text.lines().nth(line - 1).unwrap_or("").trim();
            bad.push(format!("{name}:{line}  {}", shown.chars().take(70).collect::<String>()));
        }
    }
    assert!(
        bad.is_empty(),
        "{} handler(s) on a child of a clickable element that do not stop the click, \
         so the parent receives it as well. Build the control with `widgets::action` \
         (or give it `.block_mouse_except_scroll()`):\n  {}",
        bad.len(),
        bad.join("\n  ")
    );
}

/// The walker, against text whose answer is known.
#[test]
fn the_click_walker_finds_a_leak_and_only_a_leak() {
    let sample = "\
fn a() {\n\
    div().on_click(x).child(div().on_click(y));\n\
    div().on_click(x).child(div().occlude().on_click(y));\n\
    div().on_click(x).child(action(\"id\").on_click(y));\n\
    div().child(div().on_click(y));\n\
    div().when(on, |d| d.on_mouse_down(L, z)).child(div().child(\"(\").on_click(q));\n\
    div().on_click(x).children(v.iter().map(|e| div().block_mouse_except_scroll().on_click(e)));\n\
    div().on_click(x).child(div().occlude().child(div().on_click(y)));\n\
    // div().on_click(x).child(div().on_click(y));\n\
}\n";
    assert_eq!(leaking_clicks(sample), vec![2, 6]);
}

/// A LINE is a hairline, and a corner is the one corner.
///
/// Every border in a view is `*_1` — one physical pixel, in `border_subtle`
/// or `border_strong`. The one line that is heavier, the accent on the CHOSEN
/// row or tab, comes from `widgets::edge` (`EDGE`), and a width or a radius
/// written anywhere else is a second answer to a question `widgets.rs`
/// answers: a 3px category edge beside a 2px row edge was one of them, and
/// the window read as drawn by two hands.
fn heavy_lines(text: &str) -> Vec<(usize, String)> {
    let code = code_only(text);
    let code = String::from_utf8_lossy(&code).to_string();
    let mut out = Vec::new();
    for (n, line) in code.lines().enumerate() {
        let mut rest = line;
        while let Some(at) = rest.find(".border") {
            let tail = &rest[at + ".border".len()..];
            let call: String = tail.chars().take_while(|c| *c != '(').collect();
            // `.border_color(…)` is a colour, not a width.
            let width = call.rsplit('_').next().unwrap_or("");
            let is_width = call.is_empty()
                || call.starts_with('_') && !call.contains("color") && call != "_box";
            if is_width {
                // `.border(px(..))`, `.border_l(px(..))`: a width written out.
                let raw = call.is_empty() || ["_l", "_r", "_t", "_b", "_x", "_y"].contains(&call.as_str());
                if raw || (width.chars().all(|c| c.is_ascii_digit()) && width != "1") {
                    out.push((n + 1, format!(".border{call}(")));
                }
            }
            rest = &tail[call.len().min(tail.len())..];
        }
        if let Some(at) = line.find(".rounded") {
            out.push((n + 1, line[at..].chars().take(20).collect()));
        }
    }
    out
}

#[test]
fn a_line_is_a_hairline() {
    let mut bad = Vec::new();
    for name in DRAWING.iter().chain(["menu.rs", "board.rs"].iter()) {
        let Ok(text) = std::fs::read_to_string(src_dir().join(name)) else { continue };
        for (line, what) in heavy_lines(&text) {
            bad.push(format!("{name}:{line}  {what}"));
        }
    }
    bad.sort();
    bad.dedup();
    assert!(
        bad.is_empty(),
        "{} line(s) heavier than a hairline, or a corner, written in a view.\n\
         Borders are `*_1`; the chosen-row mark is `widgets::edge`; corners are \
         square everywhere (README, Themes):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Space comes in steps of four — gpui's `p_1` is 4px, `p_2` 8px — with ONE
/// half step, 2px, for the dense rows of a list. `py(px(1.0))` next to
/// `py(px(3.0))` next to `py(px(2.0))` was three answers to one question.
fn off_scale(text: &str) -> Vec<(usize, String)> {
    let code = code_only(text);
    let code = String::from_utf8_lossy(&code).to_string();
    let mut out = Vec::new();
    for (n, line) in code.lines().enumerate() {
        for head in [".p(", ".px(", ".py(", ".pt(", ".pb(", ".pl(", ".pr(", ".m(", ".mx(", ".my(", ".mt(", ".mb(", ".ml(", ".mr(", ".gap("] {
            let mut rest = line;
            while let Some(at) = rest.find(head) {
                let tail = &rest[at + head.len()..];
                if let Some(arg) = tail.strip_prefix("px(") {
                    let lit: String = arg.chars().take_while(|c| *c != ')').collect();
                    if let Ok(v) = lit.trim().parse::<f32>() {
                        if v != 0.0 && v != 2.0 && v % 4.0 != 0.0 {
                            out.push((n + 1, format!("{head}px({lit})")));
                        }
                    }
                }
                rest = tail;
            }
        }
    }
    out
}

#[test]
fn space_comes_in_steps_of_four() {
    let mut bad = Vec::new();
    for name in DRAWING {
        let Ok(text) = std::fs::read_to_string(src_dir().join(name)) else { continue };
        for (line, what) in off_scale(&text) {
            bad.push(format!("{name}:{line}  {what}"));
        }
    }
    assert!(
        bad.is_empty(),
        "{} space(s) off the 4px scale (2px is the one half step):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// The two walkers above, against text whose answer is known.
#[test]
fn the_line_and_space_walkers_find_what_they_should() {
    let text = "d.border_1().border_color(c)\nd.border_l_3()\nd.border_b(px(2.0))\nd.rounded_md()\n// d.border_2()\n";
    let found: Vec<usize> = heavy_lines(text).into_iter().map(|(l, _)| l).collect();
    assert_eq!(found, vec![2, 3, 4]);
    let text = "d.py(px(2.0)).px(px(12.0))\nd.py(px(1.0))\nd.gap(px(3.0))\nd.px(px(ms.base()))\n";
    let found: Vec<usize> = off_scale(text).into_iter().map(|(l, _)| l).collect();
    assert_eq!(found, vec![2, 3]);
}
