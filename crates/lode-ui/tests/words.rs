//! Every word somebody reads comes out of the catalogue.
//!
//! Sixty-six did not. They were correct English and they stayed English in a
//! Bulgarian window, which reads as a translation abandoned halfway — and the
//! reason there were sixty-six is that nothing was counting. A sweep fixes the
//! ones that exist today; this is what stops the next one.
//!
//! It reads the places a literal becomes something a person reads: the label of
//! a button or a chip, a heading, a note, a row's name, a field's placeholder,
//! and the text of a `div`. What it cannot see is a literal built by `format!`
//! out of data, which is the right thing for it not to see.
//!
//! Where the line is: a WORD is in the catalogue; a NAME is not. A driver's own
//! label, a theme's filename, a font's family, a keystroke and a column's name
//! are names — they come from somewhere else and translating them would be
//! this client inventing a fact about something it did not name.

use std::path::PathBuf;

/// Where a literal becomes visible text: the call, and WHICH argument.
///
/// `btn` and `chip` take the theme, the metrics and an id before the label,
/// so the label is the fourth; everything else puts it first.
const SINKS: &[(&str, usize, &str)] = &[
    (".child", 0, "child"),
    ("btn", 3, "btn"),
    ("chip", 3, "chip"),
    ("self.small", 0, "small"),
    ("self.note", 0, "note"),
    ("self.section", 0, "section"),
    ("self.head", 0, "head"),
    ("TextInput::new", 1, "placeholder"),
    // A TOAST AND A STATUS LINE ARE READ TOO.
    //
    // They were not checked, and eighty of them had been written out in
    // English — "pick a row first", "cell copied", "nothing connected". The
    // window around them was translated, which made them worse than if
    // nothing had been: a sentence in the wrong language where everything
    // else is right reads as a bug in the program rather than as a gap in
    // the catalogue.
    ("self.toast", 0, "toast"),
    ("self.status =", 0, "status"),
];

/// The files that draw.
const DRAWING: [&str; 4] = ["app.rs", "form.rs", "settings.rs", "profile.rs"];

/// Literals that are deliberately not words.
///
/// Each one is here for a reason, and the reason is the same: it is an
/// EXAMPLE or a NAME, not a phrase. A placeholder showing `result.csv` is
/// showing a filename; one showing `ctrl-shift-k` is showing a keystroke; a
/// date in a date box is showing the shape of a date. Translating any of them
/// would be worse than leaving them.
const NOT_WORDS: &[&str] = &[
    "result.csv",
    "ctrl-shift-k",
    "2026-01-01",
    "2026-02-01",
    "bastion.example",
    "socks.example",
    "user",
    "22",
    "1080",
    "~/.ssh/id_ed25519",
    "prod/db",
];

/// Sentences that are words and are NOT in the catalogue yet, each for a
/// reason that is not this test's to fix.
///
/// The two below are in the engine RESTART path (`Message::Closed` and the
/// respawn after it), which is being reworked separately with the call-id
/// lifecycle; moving them into the catalogue belongs with that change, not
/// beside it. Take them off this list when that lands.
const HELD_BACK: &[&str] = &[];

fn src_dir() -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("src");
    p
}

/// Does this literal look like a phrase a person reads?
///
/// Two letters in a row and a letter at the start. That excludes ids
/// (`sc-out-{tab_id}`), glyphs, numbers and punctuation without excluding
/// anything short that is genuinely a word — `key` and `oid` are both three
/// characters and only one of them is a word, which is why the list above
/// exists rather than a cleverer rule.
fn looks_like_a_phrase(s: &str) -> bool {
    if s.len() < 3 || s.starts_with('\\') {
        return false;
    }
    let first = s.chars().next().unwrap_or(' ');
    if !first.is_alphabetic() {
        return false;
    }
    // An id is lower case with dashes and no spaces: `tab-confirm-run`.
    if s.contains('-') && !s.contains(' ') {
        return false;
    }
    // A format placeholder on its own is data.
    if s.starts_with('{') {
        return false;
    }
    s.chars().filter(|c| c.is_alphabetic()).count() >= 3
}

#[test]
fn every_word_somebody_reads_is_in_the_catalogue() {
    let mut stray: Vec<String> = Vec::new();
    for f in DRAWING {
        let Ok(text) = std::fs::read_to_string(src_dir().join(f)) else { continue };
        // The test module at the end is not a view.
        let code = text.split("\n#[cfg(test)]").next().unwrap_or(&text);
        // ONE CALL AT A TIME, not one line at a time.
        //
        // A call that rustfmt broke over three lines was invisible to this:
        // the sink was on one line and its literal on the next, so the whole
        // of `self.small(\n    "a chart needs …",\n    t.muted(),\n)` went
        // unseen. Comments go first, then every run of whitespace becomes one
        // space, and a line number is kept for each byte so a finding still
        // says where it is.
        let (flat, lines) = flatten(code);
        for (head, nth, kind) in SINKS {
            let mut from = 0usize;
            while let Some(at) = flat[from..].find(head) {
                let at = from + at;
                from = at + head.len();
                // An ASSIGNMENT has no parentheses to walk: the value is what
                // follows the `=`. Without this the status sink matched
                // nothing at all, and every status line went unchecked.
                let found = if head.ends_with('=') {
                    assigned(&flat[at..], head)
                } else {
                    literal_arg(&flat[at..], head, *nth)
                };
                let Some(found) = found else { continue };
                if NOT_WORDS.contains(&found.as_str()) || HELD_BACK.contains(&found.as_str()) {
                    continue;
                }
                let phrase = if found.contains('{') { says_something(&found) } else { looks_like_a_phrase(&found) };
                if !phrase {
                    continue;
                }
                stray.push(format!("{f}:{}  {kind}  {found:?}", lines[at]));
            }
        }
    }
    assert!(
        stray.is_empty(),
        "{} word(s) written out instead of taken from the catalogue.\n\
         A window in Bulgarian showing English is a translation abandoned halfway.\n\
         Add a key to `i18n.rs` and use `tr`, or add it to NOT_WORDS with a reason:\n  {}",
        stray.len(),
        stray.join("\n  ")
    );
}

/// The code with its comments gone and its whitespace squeezed, plus the
/// line each byte came from.
///
/// Strings are left alone — a literal with two spaces in it is a literal with
/// two spaces in it — which also means a `//` inside a string is not a
/// comment, and that is the one thing a naive version of this gets wrong.
fn flatten(code: &str) -> (String, Vec<usize>) {
    let (mut out, mut lines) = (String::with_capacity(code.len()), Vec::new());
    let mut line = 1usize;
    let mut chars = code.char_indices().peekable();
    let (mut in_str, mut in_comment, mut escaped, mut last_space) = (false, false, false, false);
    while let Some((_, c)) = chars.next() {
        if c == '\n' {
            line += 1;
            in_comment = false;
            if !in_str {
                if !last_space && !out.is_empty() {
                    out.push(' ');
                    lines.push(line);
                    last_space = true;
                }
                continue;
            }
        }
        if in_comment {
            continue;
        }
        if in_str {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
            out.push(c);
            lines.push(line);
            last_space = false;
            continue;
        }
        // A CHAR literal holding a quote, `'"'`, is not the start of a string:
        // taken for one, everything up to the next quote in the file was read
        // as string, comments included, and turned up as "sentences".
        if c == '\'' {
            let mut ahead = chars.clone();
            if let (Some((_, '"')), Some((_, '\''))) = (ahead.next(), ahead.next()) {
                chars.next();
                chars.next();
                out.push_str("'?'");
                lines.extend([line, line, line]);
                last_space = false;
                continue;
            }
        }
        if c == '"' {
            in_str = true;
            out.push(c);
            lines.push(line);
            last_space = false;
            continue;
        }
        if c == '/' && matches!(chars.peek(), Some((_, '/'))) {
            in_comment = true;
            continue;
        }
        if c.is_whitespace() {
            if !last_space && !out.is_empty() {
                out.push(' ');
                lines.push(line);
                last_space = true;
            }
            continue;
        }
        out.push(c);
        lines.push(line);
        last_space = false;
    }
    (out, lines)
}

/// The literal at argument `nth` of a call to `head`, when it is one.
///
/// Written out rather than pulled in: one test is not worth a regex crate in
/// the build, and what is needed is narrow — find a call, walk its arguments
/// respecting nesting, and look at one of them.
///
/// It is TESTED below, because a matcher that finds nothing makes the
/// guardrail above pass by saying nothing — which is what the first version
/// of it did.
fn literal_arg(line: &str, head: &str, nth: usize) -> Option<String> {
    let at = line.find(head)?;
    let rest = &line[at + head.len()..];
    let rest = rest.strip_prefix('(')?;
    let mut depth = 0i32;
    let mut arg = 0usize;
    let mut from = 0usize;
    for (i, c) in rest.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            // A comma inside a nested call belongs to that call.
            ',' if depth == 0 => {
                if arg == nth {
                    break;
                }
                arg += 1;
                from = i + 1;
            }
            _ => {}
        }
    }
    if arg != nth {
        return None;
    }
    literal_at(rest[from..].trim_start())
}

/// The literal an argument IS, or the template of the `format!` it is.
///
/// `format!("could not open {path}: {e}")` is a sentence a person reads with
/// two holes in it, and the first version of this test looked only for a
/// bare literal — so every message with a value in it was invisible to it,
/// which is most of the messages there are. The template is returned with
/// its holes; `words_of` takes them out. A `SharedString::from(…)` or a
/// `.into()` around either is looked through.
fn literal_at(tail: &str) -> Option<String> {
    let mut tail = tail;
    for wrap in ["SharedString::from(", "String::from(", "gpui::SharedString::from("] {
        if let Some(t) = tail.strip_prefix(wrap) {
            tail = t.trim_start();
        }
    }
    if let Some(t) = tail.strip_prefix("format!(") {
        tail = t.trim_start();
    }
    let quoted = tail.strip_prefix('"')?;
    // To the closing quote, past escaped ones.
    let mut end = None;
    let mut escaped = false;
    for (i, c) in quoted.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '"' {
            end = Some(i);
            break;
        }
    }
    Some(quoted[..end?].to_string())
}

/// The literal on the right of an assignment — `self.status = format!(…)`.
fn assigned(flat: &str, head: &str) -> Option<String> {
    let at = flat.find(head)?;
    literal_at(flat[at + head.len()..].trim_start())
}

/// A template with its `{holes}` and its escapes taken out: what is left is
/// what is written in a language.
fn words_of(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
            }
            '{' => depth += 1,
            '}' if depth > 0 => depth -= 1,
            '\\' => {
                // `\u{2192}` and `\n`: not letters anybody reads.
                if chars.peek() == Some(&'u') {
                    for n in chars.by_ref() {
                        if n == '}' {
                            break;
                        }
                    }
                } else {
                    chars.next();
                }
                out.push(' ');
            }
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// Does a template, holes taken out, still say something in English?
///
/// A run of three letters or more, somewhere. `{n} row(s)` says "row";
/// `{a}.{b}` and `{name}: {e}` say nothing, and are data put together.
fn says_something(template: &str) -> bool {
    let w = words_of(template);
    let mut run = 0;
    for c in w.chars() {
        if c.is_alphabetic() {
            run += 1;
            if run >= 3 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

/// The matcher reads what is there.
#[test]
fn the_matcher_can_tell_a_word_from_an_id() {
    assert!(looks_like_a_phrase("Save the connection"));
    assert!(looks_like_a_phrase("key"));
    assert!(!looks_like_a_phrase("tab-confirm-run"), "an id is not a word");
    assert!(!looks_like_a_phrase("{name}"), "a placeholder is data");
    assert!(!looks_like_a_phrase("12"), "a number is not a word");
    assert!(!looks_like_a_phrase("\\u{f084}"), "a glyph is not a word");
    assert!(!looks_like_a_phrase("ok"), "two letters is not enough to be sure");

    // The argument it is pointed at, and nothing else.
    assert_eq!(
        literal_arg(r#"out.child(self.small("not loaded", t.muted()))"#, "self.small", 0),
        Some("not loaded".to_string())
    );
    // A call that already goes through the catalogue has no literal there.
    assert_eq!(
        literal_arg(r#"out.child(self.small(self.tr("ui.x"), t.muted()))"#, "self.small", 0),
        None
    );
    // The FOURTH argument of a button, past an id that is itself a literal —
    // the thing that makes a naive match report every id as a word.
    assert_eq!(
        literal_arg(r#"btn(t, ms, "vault-unlock", "Unlock", Btn::Primary)"#, "btn", 3),
        Some("Unlock".to_string())
    );
    // A `format!` is a sentence with holes in it, and is read as one.
    assert_eq!(
        literal_arg(r#"self.toast(format!("could not open {path}: {e}"), true)"#, "self.toast", 0),
        Some("could not open {path}: {e}".to_string())
    );
    assert!(says_something("could not open {path}: {e}"));
    assert!(!says_something("{name}: {e}"), "data put together says nothing");
    assert!(!says_something("{}\\u{2013}{}"), "a range is punctuation");
    assert_eq!(
        assigned(r#"self.status = format!("wrote {n} row(s)");"#, "self.status ="),
        Some("wrote {n} row(s)".to_string())
    );
    // And a nested call's commas do not count as arguments.
    assert_eq!(
        literal_arg(r#"btn(t, ms, format!("f-{a}-{b}"), "Save", Btn::Primary)"#, "btn", 3),
        Some("Save".to_string())
    );
}

/// Calls whose text is for a DEVELOPER, not for the window: a panic, a log
/// line, the CLI's own help on stdout. A literal inside one of these is not
/// something a person using the window reads.
const DEV_ONLY: &[&str] = &[
    "expect(", "panic!(", "unreachable!(", "assert!(", "assert_eq!(", "debug_assert!(",
    "println!(", "eprintln!(", "log::", "tracing::", "debug!(", "info!(", "warn!(", "error!(",
    "unimplemented!(", "todo!(",
];

/// Sentences outside the catalogue that are NOT for the window, each with why.
///
/// A search word list is matched, not shown; a keymap's English label is the
/// key the catalogue looks the shown words up BY (`KEYMAP_WORDS`).
const NOT_SHOWN: &[&str] = &[
    // A key CONTEXT for gpui's keymap, not a word.
    "Workspace && !TextInput && !Editor",
    // FONT FAMILIES: names, looked up on the system as written.
    "Inconsolata LGC Nerd Font Mono",
    "Inconsolata LGC Nerd Font",
    "FiraCode Nerd Font",
    "FiraCode Nerd Font Mono",
    "JetBrainsMono Nerd Font",
    "Hack Nerd Font",
    "DejaVuSansM Nerd Font",
    "DejaVu Sans Mono",
    "Symbols Nerd Font",
    "Symbols Nerd Font Mono",
    // An EXAMPLE command in a placeholder: it is typed into a shell as it is.
    "aws rds generate-db-auth-token \u{2026}",
    "aws rds generate-db-auth-token …",
    // The keymap's GROUP ids, mapped to `km.group.*` keys by `keymap_group`.
    "THE RESULT",
    "THE WINDOW",
    // A settings SECTION id, drawn through `section_key` (`cat.sec.*`).
    "MCP GOVERNANCE",
    // A font family, and a protocol's own name.
    "Liberation Mono",
    "HTTP CONNECT",
    // The ENGINE's prefix on a refusal, matched to recognise it; never shown.
    "needs confirming:",
    // SQL a person copies, not prose.
    "SELECT * FROM {table}\\n WHERE {};",
    "INSERT INTO {table} ({})\\nVALUES ({});",
    "SELECT * FROM {table};",
    "{} IS NULL",
    "ORDER BY {col} {}",
    // The settings SEARCH words: matched against what was typed, never drawn.
    // A Bulgarian search matches the translated title and blurb as well.
    "theme colours density language font size icon json indent session",
    "keyboard shortcut binding palette",
    "log statements redaction retention history",
    "ssh bastion jump host key passphrase agent keyring port",
    "http socks5 connect bypass cidr",
    "aws sso provider credentials profile token",
    "vault wallet passphrase unlock lock master secret lvim-keyring agent",
    "command script lua pre post connect disconnect environment timeout",
    "capabilities caps sql tls tunnel edit metrics overrides",
    "external driver socket command stdio",
    "agent role approval policy class destructive admin",
    "version protocol paths build",
];

/// EVERY sentence in the client, wherever it is written — two words or more.
///
/// The test above looks at the places a literal is drawn, and a sentence that
/// travels — an `Err(String)` from the logic, shown by a toast three files
/// away; a fallback in a `match`; a field's default — was never in one of
/// them. "the engine has not described this object's columns yet" was such a
/// sentence, and it was read in English in a Bulgarian window. So this one
/// does not ask where a literal goes: three words or more of letters, in code
/// that is not a test and not a developer's message, is a sentence, and a
/// sentence comes out of the catalogue.
#[test]
fn no_sentence_is_written_outside_the_catalogue() {
    let mut stray: Vec<String> = Vec::new();
    let Ok(dir) = std::fs::read_dir(src_dir()) else { panic!("no src") };
    let mut files: Vec<_> = dir.flatten().map(|e| e.path()).collect();
    files.sort();
    for path in files {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        // The catalogue itself, and the font/glyph tables, which hold names.
        if !name.ends_with(".rs") || name == "i18n.rs" {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let code = text.split("\n#[cfg(test)]").next().unwrap_or(&text);
        // The KEYMAP table's English labels are the fallback behind
        // `KEYMAP_WORDS`, which gives each one a catalogue key (and a test in
        // `app.rs` checks every label has one). Blanked, not skipped, so the
        // line numbers after it stay right.
        let code: String = match code.find("keymap! {") {
            Some(a) => {
                let b = code[a..].find("\n}").map(|e| a + e).unwrap_or(a);
                let blank: String = code[a..b].chars().map(|c| if c == '\n' { '\n' } else { ' ' }).collect();
                format!("{}{}{}", &code[..a], blank, &code[b..])
            }
            None => code.to_string(),
        };
        let (flat, lines) = flatten(&code);
        let b = flat.as_bytes();
        let mut i = 0usize;
        while i < b.len() {
            if b[i] != b'"' {
                i += 1;
                continue;
            }
            // A raw string, a char literal's quote, or a byte string: skip.
            let start = i + 1;
            let mut j = start;
            let mut escaped = false;
            while j < b.len() {
                let c = b[j];
                if escaped {
                    escaped = false;
                } else if c == b'\\' {
                    escaped = true;
                } else if c == b'"' {
                    break;
                }
                j += 1;
            }
            let lit = &flat[start..j.min(flat.len())];
            i = j + 1;
            // What call is it inside? The nearest unclosed `(` before it.
            let before = &flat[..start.saturating_sub(1)];
            let mut depth = 0i32;
            let mut call_at = None;
            for (k, c) in before.char_indices().rev() {
                match c {
                    ')' => depth += 1,
                    '(' => {
                        if depth == 0 {
                            call_at = Some(k);
                            break;
                        }
                        depth -= 1;
                    }
                    _ => {}
                }
            }
            let call = call_at.map(|k| &before[k.saturating_sub(24)..=k]).unwrap_or("");
            if DEV_ONLY.iter().any(|d| call.ends_with(d) || call.contains(d)) {
                continue;
            }
            let words = words_of(lit);
            let n = words
                .split(|c: char| !c.is_alphabetic() && c != '\'')
                .filter(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 2)
                .count();
            if n < 2 || !lit.chars().any(|c| c == ' ') {
                continue;
            }
            // A catalogue KEY is dotted and has no spaces; anything with a
            // space in it reached here is a sentence.
            if NOT_WORDS.contains(&lit) || NOT_SHOWN.contains(&lit) || HELD_BACK.contains(&lit) {
                continue;
            }
            stray.push(format!("{name}:{}  {lit:?}", lines[start.min(lines.len() - 1)]));
        }
    }
    assert!(
        stray.is_empty(),
        "{} sentence(s) outside the catalogue:\n  {}",
        stray.len(),
        stray.join("\n  ")
    );
}
