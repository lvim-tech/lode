// lode/drivers/buffered: a fully-materialised, paged ResultStream.
//
// Many drivers get their whole result in one shot (Postgres simple protocol,
// mysql_async's collect, a Mongo command result). They share this: the rows are
// held here and handed out a page at a time, so the daemon's pager can go
// forwards AND backwards while Neovim only ever holds one page. Drivers that
// stream lazily (a live cursor) implement ResultStream directly instead.

use async_trait::async_trait;

use crate::driver::ResultStream;
use crate::spec::{Column, Value};

/// A result buffered in full, served in pages.
pub struct BufferedStream {
    columns: Vec<Column>,
    rows: Vec<Vec<Value>>,
    pos: usize,
    affected: Option<u64>,
    /// Set when the driver stopped reading because the result outgrew
    /// [`RowBudget`]: the sentence a client shows instead of a total.
    truncated: Option<String>,
}

impl BufferedStream {
    pub fn new(columns: Vec<Column>, rows: Vec<Vec<Value>>, affected: Option<u64>) -> Self {
        Self {
            columns,
            rows,
            pos: 0,
            affected,
            truncated: None,
        }
    }

    /// The same, for a result the driver stopped reading at its budget.
    pub fn cut(mut self, budget: &RowBudget) -> Self {
        self.truncated = budget.note();
        self
    }
}

/// How much of ONE result the engine will hold.
///
/// Every buffered driver read the whole result into memory, with no limit:
/// `SELECT * FROM big` took the engine's memory with it, and with it every
/// other connection the engine held. A budget is counted while rows are READ,
/// so a driver can stop reading — not merely throw rows away after they have
/// all arrived — and the result says it was cut, so a person is never shown a
/// partial table as the whole one.
///
/// Bytes, not rows: a million narrow rows are fine and ten thousand rows of
/// blobs are not. The size is an estimate of what the engine holds (the
/// strings and their headers), which is what runs out.
///
/// `LODE_MAX_RESULT_MB` sets it (default 512); `0` turns it off.
pub struct RowBudget {
    left: Option<usize>,
    rows: usize,
    cut: bool,
}

impl Default for RowBudget {
    fn default() -> Self {
        Self::new()
    }
}

impl RowBudget {
    pub const DEFAULT_MB: usize = 512;

    pub fn new() -> Self {
        let mb = std::env::var("LODE_MAX_RESULT_MB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(Self::DEFAULT_MB);
        Self::of_bytes(if mb == 0 { None } else { Some(mb.saturating_mul(1024 * 1024)) })
    }

    pub fn of_bytes(limit: Option<usize>) -> Self {
        Self { left: limit, rows: 0, cut: false }
    }

    /// Count one row. `false` means the budget is spent: the driver stops
    /// reading, and keeps the rows it has (this one is not kept).
    pub fn take(&mut self, row: &[Value]) -> bool {
        if self.cut {
            return false;
        }
        if let Some(left) = self.left.as_mut() {
            let size = row_size(row);
            if size > *left {
                self.cut = true;
                return false;
            }
            *left -= size;
        }
        self.rows += 1;
        true
    }

    /// Keep only what fits of rows a driver already holds in full.
    ///
    /// For a driver whose client library hands over the whole result at once
    /// (an HTTP body, an unpaged CQL result, a synchronous fetch-all) the peak
    /// cannot be avoided here, but the engine need not go on HOLDING all of it
    /// for as long as the call lives, and the result still says it was cut.
    pub fn keep(&mut self, mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
        let fits = rows.iter().take_while(|r| self.take(r)).count();
        rows.truncate(fits);
        rows.shrink_to_fit();
        rows
    }

    /// The budget in bytes, for a server that can be asked to stop at a size.
    pub fn bytes(&self) -> Option<usize> {
        self.left
    }

    pub fn is_cut(&self) -> bool {
        self.cut
    }

    /// What a client is told about a cut result.
    pub fn note(&self) -> Option<String> {
        self.cut.then(|| {
            format!(
                "only the first {} rows were read: the result is larger than the engine holds for one query (LODE_MAX_RESULT_MB). Narrow it with WHERE or LIMIT.",
                self.rows
            )
        })
    }
}

/// An estimate of the memory one row holds.
pub fn row_size(row: &[Value]) -> usize {
    const SLOT: usize = std::mem::size_of::<Value>();
    row.iter()
        .map(|v| {
            SLOT + match v {
                Value::Text(s) | Value::Timestamp(s) | Value::Oid(s) => s.len(),
                Value::Bytes { b64, .. } => b64.len(),
                Value::Ext { text, key } => text.len() + key.len(),
                Value::Json(j) => j.to_string().len(),
                Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_) => 0,
            }
        })
        .sum::<usize>()
        + std::mem::size_of::<Vec<Value>>()
}

#[async_trait]
impl ResultStream for BufferedStream {
    fn columns(&self) -> &[Column] {
        &self.columns
    }

    fn affected(&self) -> Option<u64> {
        if self.rows.is_empty() {
            self.affected
        } else {
            None
        }
    }

    fn total(&self) -> Option<usize> {
        // The whole result is materialised here, so the total is exact and known up front — every driver
        // that buffers (all of them except the Mongo live cursor) gets its `1–50 / N` counter for free. A
        // pure write (rows empty, an affected count) has no row total.
        if self.rows.is_empty() && self.affected.is_some() {
            None
        } else {
            Some(self.rows.len())
        }
    }

    async fn next_page(&mut self, n: usize) -> anyhow::Result<Option<Vec<Vec<Value>>>> {
        if self.pos >= self.rows.len() {
            return Ok(None);
        }
        let end = self.pos.saturating_add(n).min(self.rows.len());
        // MOVED out, not cloned: the server keeps every page it pulls (so it
        // can page backwards), and a clone left each row held twice — once
        // here and once there — for as long as the call lived.
        let page = self.rows[self.pos..end].iter_mut().map(std::mem::take).collect();
        self.pos = end;
        Ok(Some(page))
    }

    fn truncated(&self) -> Option<String> {
        self.truncated.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_row(n: usize) -> Vec<Value> {
        vec![Value::Text("x".repeat(n))]
    }

    #[test]
    fn a_budget_stops_reading_and_says_how_much_was_read() {
        let one = row_size(&text_row(1000));
        let mut b = RowBudget::of_bytes(Some(one * 3 + 1));
        assert!(b.take(&text_row(1000)));
        assert!(b.take(&text_row(1000)));
        assert!(b.take(&text_row(1000)));
        assert!(!b.take(&text_row(1000)));
        assert!(!b.take(&text_row(1)), "once spent, it stays spent");
        assert!(b.is_cut());
        assert!(b.note().unwrap().contains("first 3 rows"));
    }

    #[test]
    fn no_budget_never_cuts() {
        let mut b = RowBudget::of_bytes(None);
        for _ in 0..1000 {
            assert!(b.take(&text_row(10_000)));
        }
        assert!(b.note().is_none());
    }

    #[tokio::test]
    async fn pages_move_rows_out_and_keep_the_total() {
        let rows: Vec<Vec<Value>> = (0..5).map(|i| vec![Value::Int(i)]).collect();
        let mut s = BufferedStream::new(Vec::new(), rows, None);
        let a = s.next_page(2).await.unwrap().unwrap();
        let b = s.next_page(10).await.unwrap().unwrap();
        assert_eq!(a.len() + b.len(), 5);
        assert!(matches!(b[0][0], Value::Int(2)));
        assert_eq!(s.total(), Some(5));
        assert!(s.next_page(1).await.unwrap().is_none());
        assert!(s.next_page(usize::MAX).await.unwrap().is_none(), "a huge page cannot overflow");
    }
}
