//! The context menu: what a right click offers, and where.
//!
//! WHY IT MATTERS MORE THAN IT LOOKS. Half of what this client can do has no
//! visible control at all. A connection can be renamed only by opening its
//! window; a node's DDL can be copied only by opening a tab and switching
//! views; a row can be copied only as part of an export. Every one of them is
//! one line of code away from being reachable, and the thing they are missing
//! is a place to put it.
//!
//! WHAT IS IN THIS FILE: the decision of WHICH items a target offers, as a pure
//! function with a test, and the state of an open menu. What it looks like is
//! drawn in `app.rs` beside the palette, because it is the same shape — an
//! overlay, drawn last, closed by escape — and two of those would drift.

use serde_json::Value;

/// What was right-clicked.
///
/// The target carries what the ITEMS need, so deciding the list is a pure
/// function of it rather than a reach back into the workspace: `menu_for` can
/// then be tested, which is the only way a list of eleven items per target
/// stays correct.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// The column of one builder condition: the object's columns to pick from.
    CondColumn { tab: u64, cond: u64, columns: Vec<String> },
    /// A saved connection, whether it is open, and whether the engine is new
    /// enough to file it in a folder.
    Connection { name: String, live: bool, folders: bool },
    /// One COLUMN of an object, or one of its indexes.
    ///
    /// Carries what the statement will be built from and the labels the DRIVER
    /// declared. The labels travel with the target because the menu must not
    /// invent them: a dialect with no `RENAME COLUMN` has a different word for
    /// it, and this window is not the place that knows which.
    Field {
        conn: String,
        table: String,
        schema: Option<String>,
        /// The column, or the index's name when `index` is set.
        field: String,
        /// Whether this is an index rather than a column.
        index: bool,
        /// `(op, label)` for each change this driver can write out.
        ops: Vec<(String, String)>,
    },
    /// A node of the schema tree.
    Node {
        conn: String,
        name: String,
        schema: Option<String>,
        kind: String,
        has_ddl: bool,
        /// `(op, label)` for each thing this driver can CREATE here — a
        /// table, a collection. Empty where the driver declares none, and
        /// the labels are the driver's for the same reason the field menu's
        /// are: this window has no word for a dialect it has never met.
        new_ops: Vec<(String, String)>,
        /// `(op, label)` for what can be done TO this object — dropping it.
        /// Empty on a node that is not one.
        object_ops: Vec<(String, String)>,
    },
    /// A row of the grid: which tab, which row, and whether this result can be
    /// written to at all.
    Row { tab: u64, row: usize, editable: bool },
    /// A tab of the strip.
    Tab { tab: u64, others: bool },
    /// Something saved under a name, on a connection.
    Saved { conn: String, name: String, kind: SavedKind },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedKind {
    Query,
    Chart,
    Board,
}

/// What one item does. Carried out by the workspace — this file decides nothing
/// about how.
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Connect(String),
    Disconnect(String),
    EditConnection(String),
    RemoveConnection(String),
    RefreshConnection(String),
    /// Ask which folder to file it in. An empty answer takes it out of one.
    MoveToFolder(String),
    /// Write a schema change into the editor. The OP is the driver's word for
    /// it, and the statement comes from the driver's template.
    Ddl {
        conn: String,
        table: String,
        schema: Option<String>,
        field: String,
        op: String,
        index: bool,
    },
    /// Put a name on the clipboard. The commonest thing anybody wants from a
    /// tree and the one thing it could not do.
    CopyText(String),
    OpenNode { conn: String, name: String, schema: Option<String>, kind: String },
    /// The node's fields and indexes, open or shut.
    InsideNode { conn: String, name: String, schema: Option<String>, kind: String },
    CopyDdl { conn: String, name: String, schema: Option<String> },
    InsertIntoEditor(String),
    CopyRowTsv { tab: u64, row: usize },
    CopyRowSelect { tab: u64, row: usize },
    CopyRowInsert { tab: u64, row: usize },
    ShowRow { tab: u64, row: usize },
    EditRow { tab: u64, row: usize },
    /// The whole row at once, as JSON — the same write, chosen a different
    /// way. Offered beside the field-by-field one because which of the two
    /// is less work depends entirely on how many fields are changing.
    EditDoc { tab: u64, row: usize },
    DeleteRow { tab: u64, row: usize },
    /// A row that is not there yet, so it names no row — only the tab whose
    /// object it would go into.
    NewRow { tab: u64 },
    CloseTab(u64),
    CloseOtherTabs(u64),
    DuplicateTab(u64),
    OpenSaved { conn: String, name: String, kind: SavedKind },
    RemoveSaved { conn: String, name: String, kind: SavedKind },
    /// A column chosen for one condition of a tab's builder, by the
    /// condition's stable id.
    PickCondColumn { tab: u64, cond: u64, column: String },
}

/// One line of the menu.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// The catalogue key, not the words — the menu is chrome like everything
    /// else.
    ///
    /// Empty when the words come from the ENGINE instead: a driver's own label
    /// for a schema change is not in this client's catalogue, and cannot be —
    /// the dialects this build has never met have labels too. `words` carries
    /// it in that case.
    pub key: &'static str,
    /// The words themselves, when they are the engine's rather than this
    /// client's. Empty whenever `key` is set.
    pub words: String,
    pub act: Act,
    /// False when the item belongs on this target but cannot be used now. SHOWN
    /// and dimmed rather than hidden: a menu whose length changes with the
    /// state is a menu nobody learns the shape of, and "why is Delete row not
    /// there" has no answer while "why is it grey" has one.
    pub enabled: bool,
}

impl Item {
    fn on(key: &'static str, act: Act) -> Self {
        Item { key, words: String::new(), act, enabled: true }
    }
    fn off(key: &'static str, act: Act) -> Self {
        Item { key, words: String::new(), act, enabled: false }
    }
    /// An item whose words came from the engine. See `Item::key`.
    fn named(words: String, act: Act) -> Self {
        Item { key: "", words, act, enabled: true }
    }
}

/// The menu for a target.
pub fn menu_for(target: &Target) -> Vec<Item> {
    match target {
        Target::Connection { name, live, folders } => {
            let n = name.clone();
            vec![
                if *live {
                    Item::on("menu.disconnect", Act::Disconnect(n.clone()))
                } else {
                    Item::on("menu.connect", Act::Connect(n.clone()))
                },
                if *live {
                    Item::on("menu.refresh", Act::RefreshConnection(n.clone()))
                } else {
                    Item::off("menu.refresh", Act::RefreshConnection(n.clone()))
                },
                Item::on("menu.edit", Act::EditConnection(n.clone())),
                // The FOLDER lives in the engine's store, so an engine that
                // does not have the field cannot be asked — dimmed rather than
                // hidden, so the menu is the same shape against either.
                if *folders {
                    Item::on("menu.move_to", Act::MoveToFolder(n.clone()))
                } else {
                    Item::off("menu.move_to", Act::MoveToFolder(n.clone()))
                },
                Item::on("menu.copy_name", Act::CopyText(n.clone())),
                Item::on("menu.remove", Act::RemoveConnection(n)),
            ]
        }
        Target::Node { conn, name, schema, kind, has_ddl, new_ops, object_ops } => {
            let open = Act::OpenNode {
                conn: conn.clone(),
                name: name.clone(),
                schema: schema.clone(),
                kind: kind.clone(),
            };
            let inside = Act::InsideNode {
                conn: conn.clone(),
                name: name.clone(),
                schema: schema.clone(),
                kind: kind.clone(),
            };
            let ddl = Act::CopyDdl { conn: conn.clone(), name: name.clone(), schema: schema.clone() };
            let mut out = vec![
                Item::on("menu.open", open),
                Item::on("menu.inside", inside),
                Item::on("menu.insert_name", Act::InsertIntoEditor(name.clone())),
                Item::on("menu.copy_name", Act::CopyText(name.clone())),
                // The engine answers DDL only for the drivers that have it, and
                // the node says which it is.
                if *has_ddl {
                    Item::on("menu.copy_ddl", ddl)
                } else {
                    Item::off("menu.copy_ddl", ddl)
                },
            ];
            // What is done TO this object first — it is about the thing
            // that was clicked — and then what is MADE here, which is not.
            for (op, label) in object_ops {
                out.push(Item::named(
                    label.clone(),
                    Act::Ddl {
                        conn: conn.clone(),
                        table: name.clone(),
                        schema: schema.clone(),
                        field: String::new(),
                        op: op.clone(),
                        index: false,
                    },
                ));
            }
            // The schema a new object is made in is worked out by the caller,
            // which is the only side that knows whether this node is a schema
            // or something inside one.
            for (op, label) in new_ops {
                out.push(Item::named(
                    label.clone(),
                    Act::Ddl {
                        conn: conn.clone(),
                        table: String::new(),
                        schema: schema.clone(),
                        field: String::new(),
                        op: op.clone(),
                        index: false,
                    },
                ));
            }
            out
        }
        Target::Field { conn, table, schema, field, index, ops } => {
            let mut out = vec![
                Item::on("menu.insert_name", Act::InsertIntoEditor(field.clone())),
                Item::on("menu.copy_name", Act::CopyText(field.clone())),
            ];
            // ALL of them: what fits was decided by the DRIVER's own
            // `scope` before this was called. This used to read
            // `if index { op == "drop_index" } else { … }` — a guess from
            // one op's name, which a dialect's second index operation would
            // have had offered on columns.
            for (op, label) in ops {
                // The DRIVER's label, pushed through rather than looked up:
                // the catalogue here has no word for a dialect it has never
                // met, and inventing one is how a client ends up offering
                // `RENAME COLUMN` on a server that has no such statement.
                out.push(Item::named(
                    label.clone(),
                    Act::Ddl {
                        conn: conn.clone(),
                        table: table.clone(),
                        schema: schema.clone(),
                        field: field.clone(),
                        op: op.clone(),
                        index: *index,
                    },
                ));
            }
            out
        }
        Target::Row { tab, row, editable } => {
            let (tab, row) = (*tab, *row);
            vec![
                Item::on("menu.show_row", Act::ShowRow { tab, row }),
                Item::on("menu.copy_row", Act::CopyRowTsv { tab, row }),
                Item::on("menu.copy_select", Act::CopyRowSelect { tab, row }),
                Item::on("menu.copy_insert", Act::CopyRowInsert { tab, row }),
                // A result that is not a table cannot be written to, and the
                // engine is the one that says so — see `caps.edit`.
                if *editable {
                    Item::on("menu.edit_row", Act::EditRow { tab, row })
                } else {
                    Item::off("menu.edit_row", Act::EditRow { tab, row })
                },
                if *editable {
                    Item::on("menu.edit_doc", Act::EditDoc { tab, row })
                } else {
                    Item::off("menu.edit_doc", Act::EditDoc { tab, row })
                },
                // ADDING ONE, beside removing one. The same `editable` —
                // which is the engine's `caps.edit` and a tab that is an
                // object — because it is the same promise about the same
                // table.
                if *editable {
                    Item::on("menu.new_row", Act::NewRow { tab })
                } else {
                    Item::off("menu.new_row", Act::NewRow { tab })
                },
                if *editable {
                    Item::on("menu.delete_row", Act::DeleteRow { tab, row })
                } else {
                    Item::off("menu.delete_row", Act::DeleteRow { tab, row })
                },
            ]
        }
        // One line per column, the current one first in the list's own
        // order: a picker that was a chip stepping one column per click took
        // thirty clicks to reach the thirtieth.
        Target::CondColumn { tab, cond, columns } => columns
            .iter()
            .map(|c| Item::named(c.clone(), Act::PickCondColumn { tab: *tab, cond: *cond, column: c.clone() }))
            .collect(),
        Target::Tab { tab, others } => {
            let tab = *tab;
            vec![
                Item::on("menu.close_tab", Act::CloseTab(tab)),
                if *others {
                    Item::on("menu.close_others", Act::CloseOtherTabs(tab))
                } else {
                    Item::off("menu.close_others", Act::CloseOtherTabs(tab))
                },
                Item::on("menu.duplicate_tab", Act::DuplicateTab(tab)),
            ]
        }
        Target::Saved { conn, name, kind } => vec![
            Item::on(
                "menu.open",
                Act::OpenSaved { conn: conn.clone(), name: name.clone(), kind: *kind },
            ),
            Item::on("menu.copy_name", Act::CopyText(name.clone())),
            Item::on(
                "menu.remove",
                Act::RemoveSaved { conn: conn.clone(), name: name.clone(), kind: *kind },
            ),
        ],
    }
}

/// An open menu: what it is about, where it was opened, and which line is
/// under the keyboard.
pub struct Open {
    pub target: Target,
    pub at: (f32, f32),
    pub sel: usize,
}

impl Open {
    pub fn new(target: Target, at: (f32, f32)) -> Self {
        Open { target, at, sel: 0 }
    }

    pub fn items(&self) -> Vec<Item> {
        menu_for(&self.target)
    }

    /// Move the highlight, skipping what cannot be used — stopping on a dimmed
    /// line would look like a menu that has stopped responding.
    pub fn step(&mut self, by: isize) {
        let items = self.items();
        let n = items.len();
        if n == 0 {
            return;
        }
        let mut at = self.sel as isize;
        for _ in 0..n {
            at = (at + by).rem_euclid(n as isize);
            if items[at as usize].enabled {
                self.sel = at as usize;
                return;
            }
        }
    }

    /// What pressing Enter would do, if anything.
    pub fn chosen(&self) -> Option<Act> {
        self.items().get(self.sel).filter(|i| i.enabled).map(|i| i.act.clone())
    }
}

/// One row of a result as tab-separated values.
///
/// TSV because that is what a spreadsheet and a terminal both understand, and
/// because a row copied as CSV has to decide about quoting — a decision that is
/// wrong for one of the two.
pub fn row_tsv(columns: &[String], row: &[Value]) -> String {
    let _ = columns;
    row.iter().map(cell_text).collect::<Vec<_>>().join("\t")
}

/// The same, with the column names above it.
pub fn page_tsv(columns: &[String], rows: &[Vec<Value>]) -> String {
    let mut out = columns.join("\t");
    for r in rows {
        out.push('\n');
        out.push_str(&row_tsv(columns, r));
    }
    out
}

/// One cell as text, for the clipboard.
///
/// A tab or a newline INSIDE a value would break the format it is being put
/// into, so they become spaces. Lossy, and deliberately: a paste that moves a
/// column over by one is worse than a paste that loses a line break.
pub fn cell_text(v: &Value) -> String {
    let raw = match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    raw.replace(['\t', '\n', '\r'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A FIELD's menu offers what it was GIVEN, and nothing else.
    ///
    /// The labels come from the ENGINE and are pushed through rather than
    /// looked up: this catalogue has no word for a dialect it has never met,
    /// and inventing one is how a client offers `RENAME COLUMN` on a server
    /// that has no such statement.
    ///
    /// Which ops reach here is no longer this file's decision either. It used
    /// to read `if index { op == "drop_index" } else { … }` — a guess from
    /// one op's name — and the driver now says what each op is done to, so
    /// the caller sends the ones that apply. What is checked here is that
    /// every one of them arrives, in order, with its own words.
    #[test]
    fn a_field_offers_the_changes_its_driver_can_write() {
        let on_a_column = vec![
            ("add_column".to_string(), "Add a column…".to_string()),
            ("rename_column".to_string(), "Rename this column…".to_string()),
            ("drop_column".to_string(), "Drop this column".to_string()),
            ("create_index".to_string(), "Index this column…".to_string()),
        ];
        let col = menu_for(&Target::Field {
            conn: "c".into(),
            table: "users".into(),
            schema: None,
            field: "email".into(),
            index: false,
            ops: on_a_column.clone(),
        });
        let words: Vec<String> = col
            .iter()
            .map(|i| if i.key.is_empty() { i.words.clone() } else { i.key.to_string() })
            .collect();
        // The two that are always there, then the four it was given.
        assert_eq!(words.len(), 2 + on_a_column.len(), "{words:?}");
        for (_, label) in &on_a_column {
            assert!(words.contains(label), "{label} is missing from {words:?}");
        }

        let on_an_index = vec![("drop_index".to_string(), "Drop this index".to_string())];
        let idx = menu_for(&Target::Field {
            conn: "c".into(),
            table: "users".into(),
            schema: None,
            field: "idx_users_email".into(),
            index: true,
            ops: on_an_index,
        });
        let words: Vec<String> = idx
            .iter()
            .map(|i| if i.key.is_empty() { i.words.clone() } else { i.key.to_string() })
            .collect();
        assert_eq!(words.len(), 3, "{words:?}");
        assert!(words.contains(&"Drop this index".to_string()));
        assert!(
            !words.contains(&"Add a column…".to_string()),
            "an index has no type to add"
        );
    }

    #[test]
    fn a_connection_offers_what_it_can_do_now() {
        let shut =
            menu_for(&Target::Connection { name: "prod".into(), live: false, folders: true });
        let keys: Vec<&str> = shut.iter().map(|i| i.key).collect();
        assert_eq!(
            keys,
            vec![
                "menu.connect",
                "menu.refresh",
                "menu.edit",
                "menu.move_to",
                "menu.copy_name",
                "menu.remove"
            ]
        );
        // Refresh means nothing on a connection that is not open — SHOWN and
        // dimmed, so the menu is the same shape either way.
        assert!(!shut[1].enabled);

        let open = menu_for(&Target::Connection { name: "prod".into(), live: true, folders: true });
        assert_eq!(open[0].key, "menu.disconnect");
        assert!(open[1].enabled);
        assert_eq!(open.len(), shut.len(), "the shape does not change with the state");

        // An engine too old for folders dims that line and keeps the shape.
        let old =
            menu_for(&Target::Connection { name: "prod".into(), live: true, folders: false });
        assert_eq!(old.len(), open.len());
        assert!(!old.iter().find(|i| i.key == "menu.move_to").unwrap().enabled);
    }

    #[test]
    fn a_node_offers_its_ddl_only_where_the_engine_has_one() {
        let with = menu_for(&Target::Node {
            conn: "c".into(),
            name: "users".into(),
            schema: Some("public".into()),
            kind: "table".into(),
            has_ddl: true,
            new_ops: vec![("create_table".into(), "New table\u{2026}".into())],
            object_ops: vec![("drop_table".into(), "Drop this table".into())],
        });
        assert!(with.iter().find(|i| i.key == "menu.copy_ddl").unwrap().enabled);
        let without = menu_for(&Target::Node {
            conn: "c".into(),
            name: "users".into(),
            schema: None,
            kind: "collection".into(),
            has_ddl: false,
            new_ops: Vec::new(),
            object_ops: Vec::new(),
        });
        assert!(!without.iter().find(|i| i.key == "menu.copy_ddl").unwrap().enabled);
        // A driver that can make a table offers one more line, and a driver
        // that cannot does not pretend to: the lines are the ENGINE's.
        // A driver that can make and drop a table offers two more lines, and
        // one that can do neither does not pretend to: the lines are the
        // ENGINE's, and so is their order — what is done TO the thing that
        // was clicked comes before what is made beside it.
        assert_eq!(with.len(), without.len() + 2);
        let words: Vec<&str> = with.iter().map(|i| i.words.as_str()).collect();
        let drop_at = words.iter().position(|w| *w == "Drop this table").expect("the drop");
        let new_at = words.iter().position(|w| *w == "New table\u{2026}").expect("the new");
        assert!(drop_at < new_at, "{words:?}");
    }

    #[test]
    fn a_row_offers_writing_only_where_it_is_allowed() {
        let ro = menu_for(&Target::Row { tab: 1, row: 4, editable: false });
        for key in ["menu.show_row", "menu.copy_row", "menu.copy_select", "menu.copy_insert"] {
            assert!(ro.iter().find(|i| i.key == key).unwrap().enabled, "{key}");
        }
        for key in ["menu.edit_row", "menu.delete_row"] {
            assert!(!ro.iter().find(|i| i.key == key).unwrap().enabled, "{key}");
        }
        let rw = menu_for(&Target::Row { tab: 1, row: 4, editable: true });
        assert!(rw.iter().all(|i| i.enabled));
    }

    #[test]
    fn close_others_needs_others() {
        let alone = menu_for(&Target::Tab { tab: 7, others: false });
        assert!(!alone.iter().find(|i| i.key == "menu.close_others").unwrap().enabled);
        let crowd = menu_for(&Target::Tab { tab: 7, others: true });
        assert!(crowd.iter().find(|i| i.key == "menu.close_others").unwrap().enabled);
    }

    /// The highlight never rests on a line that cannot be used, and it comes
    /// back round rather than stopping at the end.
    #[test]
    fn the_highlight_skips_what_is_dimmed() {
        let mut open = Open::new(Target::Row { tab: 1, row: 0, editable: false }, (0.0, 0.0));
        assert_eq!(open.sel, 0);
        for _ in 0..4 {
            open.step(1);
        }
        // Items 4 and 5 are dimmed, so four steps from 0 wrap back to 0.
        assert_eq!(open.sel, 0, "wrapped past the two dimmed lines");
        assert!(open.chosen().is_some());

        // Backwards lands on the last USABLE line, which is 3.
        let mut open = Open::new(Target::Row { tab: 1, row: 0, editable: false }, (0.0, 0.0));
        open.step(-1);
        assert_eq!(open.sel, 3);

        // A menu whose every line is usable still moves one at a time.
        let mut open = Open::new(Target::Tab { tab: 1, others: true }, (0.0, 0.0));
        open.step(1);
        assert_eq!(open.sel, 1);
        open.step(1);
        assert_eq!(open.sel, 2);
        open.step(1);
        assert_eq!(open.sel, 0);
    }

    /// A tab or a newline inside a value must not move a column over by one.
    #[test]
    fn a_copied_row_keeps_its_shape() {
        use serde_json::json;
        let cols = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let row = vec![json!("one\ttwo"), json!("line\nbreak"), Value::Null];
        let tsv = row_tsv(&cols, &row);
        assert_eq!(tsv.matches('\t').count(), 2, "exactly two separators: {tsv:?}");
        assert!(!tsv.contains('\n'));
        assert_eq!(tsv, "one two\tline break\t");

        let page = page_tsv(&cols, &[row]);
        assert_eq!(page.lines().count(), 2, "a heading and a row");
        assert!(page.starts_with("a\tb\tc\n"));

        // Numbers and booleans come out as themselves, not as JSON strings.
        let row = vec![json!(12), json!(true), json!(1.5)];
        assert_eq!(row_tsv(&cols, &row), "12\ttrue\t1.5");
    }
}
