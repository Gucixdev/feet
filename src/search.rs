//! Search across panes. The lines of a running session come from its server, those of any other from what is
//! saved of it.

use std::io;
use std::path::Path;

use crate::pane::is_restored_marker;
use crate::store;
use crate::vt::grid::{Row, SPACER};

/// The most that one search of one session brings back.
pub const MAX_FOUND: usize = 1 << 20;

/// The lines of text in these rows: a row that goes on in the next is one line with it.
pub fn lines(rows: impl Iterator<Item = Row>) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut rows = rows.peekable();
    while let Some(mut row) = rows.next() {
        let next = rows.peek().filter(|next| row.wraps && !is_restored_marker(next));
        let goes_on = next.is_some();
        // The blank cell left at the end where a wide character did not fit is not part of the text.
        if next.is_some_and(|next| row.filled(next)) {
            row.cells.pop();
        }
        for cell in row.cells.iter().filter(|c| c.ch != SPACER) {
            line.push(cell.ch);
            line.push_str(cell.marks.as_deref().unwrap_or(""));
        }
        if !goes_on {
            line.truncate(line.trim_end_matches(' ').len());
            lines.push(std::mem::take(&mut line));
        }
    }
    lines
}

/// Adds `SESSION:PANE:LINE: text` for each line of a pane that has the query. In a query without capitals the
/// case does not matter. Nothing more is added once `found` is `MAX_FOUND` long.
pub fn matches(found: &mut String, query: &str, session: &str, pane: u32, lines: &[String]) {
    let any_case = !query.chars().any(char::is_uppercase);
    for (number, line) in lines.iter().enumerate() {
        if found.len() >= MAX_FOUND {
            return;
        }
        let has = match any_case {
            true => line.to_lowercase().contains(query),
            false => line.contains(query),
        };
        if has {
            found.push_str(&format!("{session}:{pane}:{}: {line}\n", number + 1));
        }
    }
}

/// Searches what is saved of a session, without changing it.
pub fn saved(root: &Path, session: &str, query: &str) -> io::Result<String> {
    let mut found = String::new();
    let Some(layout) = store::session_layout(root, session)? else { return Ok(found) };
    for pane in layout.root.panes() {
        let kept = store::load_pane(root, session, pane)?;
        let rows = store::restored(&kept.history).chain(kept.screen);
        matches(&mut found, query, session, pane, &lines(rows));
    }
    Ok(found)
}
