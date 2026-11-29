//! The rows of one pane that can be scrolled back to. They are kept in the store's encoding, which is much
//! smaller than cells.

use std::collections::VecDeque;

use crate::store;
use crate::vt::grid::{self, Row};

#[derive(Debug)]
pub struct Scrollback {
    rows: VecDeque<Box<[u8]>>,
    bytes: u64,
    max_rows: usize,
    max_bytes: u64,
    /// The number of the oldest row. A row keeps its number for as long as it is kept.
    first: u64,
}

impl Scrollback {
    pub fn new(max_rows: usize, max_bytes: u64) -> Scrollback {
        Scrollback { rows: VecDeque::new(), bytes: 0, max_rows: max_rows.max(1), max_bytes, first: 0 }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn first(&self) -> u64 {
        self.first
    }

    pub fn push(&mut self, row: &Row) {
        self.add(store::encode_row(row));
    }

    /// Row `index`, 0 being the oldest.
    pub fn row(&self, index: usize) -> Option<Row> {
        self.rows.get(index).map(|data| store::decode_row(data))
    }

    /// Cuts the lines again for a width of `cols`. The rows are numbered anew from the oldest one.
    pub fn reflow(&mut self, cols: usize) {
        let mut old = std::mem::take(&mut self.rows).into_iter();
        self.bytes = 0;
        let mut line: Vec<Row> = Vec::new();
        loop {
            let data = old.next();
            if let Some(data) = &data {
                let row = store::decode_row(data);
                let goes_on = row.wraps;
                line.push(row);
                if goes_on {
                    continue;
                }
            }
            match line.as_slice() {
                [] => {}
                // Most rows are a line of their own and fit: they stay as they are.
                [row] if !row.wraps && row.cells.len() <= cols => self.add(store::encode_row(row)),
                rows => {
                    let wraps = rows.last().is_some_and(|r| r.wraps);
                    for (_, row) in grid::cut(&grid::join(rows), cols, wraps, false) {
                        self.add(store::encode_row(&row));
                    }
                }
            }
            line.clear();
            if data.is_none() {
                break;
            }
        }
    }

    fn add(&mut self, data: Vec<u8>) {
        self.bytes += data.len() as u64;
        self.rows.push_back(data.into_boxed_slice());
        while self.rows.len() > self.max_rows || (self.bytes > self.max_bytes && self.rows.len() > 1) {
            let gone = self.rows.pop_front().expect("more than none");
            self.bytes -= gone.len() as u64;
            self.first += 1;
        }
    }

    pub fn clear(&mut self) {
        self.first += self.rows.len() as u64;
        self.rows = VecDeque::new();
        self.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vt::grid::Style;

    #[test]
    fn the_oldest_rows_go_first_and_numbers_stay() {
        let mut back = Scrollback::new(3, 1 << 20);
        for text in ["a", "b", "c", "d", "e"] {
            back.push(&Row::plain(text, Style::default()));
        }
        assert_eq!((back.len(), back.first()), (3, 2));
        assert_eq!(back.row(0).unwrap().text(), "c");
        assert_eq!(back.row(3), None);
        back.clear();
        back.push(&Row::plain("f", Style::default()));
        assert_eq!((back.len(), back.first()), (1, 5));
        // The byte limit also holds, but one row always stays.
        let mut back = Scrollback::new(100, 40);
        for _ in 0..10 {
            back.push(&Row::plain("0123456789", Style::default()));
        }
        assert_eq!(back.len(), 1);
    }
}
