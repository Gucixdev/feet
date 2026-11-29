//! The saved sessions on disk: layout, pane history and screen snapshot.
//!
//! ```text
//! <root>/sessions/<name>/lock               held by the feet that runs the session
//! <root>/sessions/<name>/layout             the tree of splits; directory and title of each pane
//! <root>/sessions/<name>/panes/ID/history.N segments, appended to; N grows
//! <root>/sessions/<name>/panes/ID/screen    what has not scrolled off yet
//! ```
//!
//! Numbers are little-endian. A segment is a header (magic, version, number of its first row, checksum) and
//! records. A record is `len, checksum(len, payload), payload, slot, slot`, where the payload is one encoded row
//! and a slot is `count, checksum(record checksum, count, slot number)`: how many times in a row that row came.
//! The count is the larger valid one of the two slots, and a new count goes into the other slot, so a torn
//! update leaves the older count. This is the only thing ever rewritten in a segment.
//!
//! `layout` and `screen` are one checked block each, replaced atomically.
//!
//! Every row has a number: the rows that came before it in this pane. The snapshot records the number of the
//! next row to enter the history. A history that goes further than that has taken rows from the top of the
//! snapshot, and loading drops them there, so no row is lost or shown twice.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::MOST_ROWS;
use crate::layout::{Axis, Node};
use crate::vt::grid::{Cell, Color, Row, Style, DIM, SPACER};
use crate::vt::width::width;

/// The history keeps at most this many records and this many bytes. Whole segments are dropped, oldest first.
pub const MAX_ROWS: usize = 50_000;
pub const MAX_BYTES: u64 = 64 << 20;

const VERSION: u32 = 1;
const SEGMENT_MAGIC: &[u8; 4] = b"FTHS";
const SCREEN_MAGIC: &[u8; 4] = b"FTSC";
const LAYOUT_MAGIC: &[u8; 4] = b"FTLO";
/// Version 1 of the layout, written before there were splits, is still read.
const LAYOUT_VERSION: u32 = 2;
/// Panes in one session. Their ids stay below `MAX_ID`.
pub const MAX_PANES: usize = 64;
const MAX_ID: u32 = 1 << 24;
const SEGMENT_HEADER: usize = 20;
const SLOT: usize = 8;
/// A segment is full at this many records or bytes.
const SEGMENT_RECORDS: usize = 5000;
const SEGMENT_BYTES: u64 = 4 << 20;
/// Limits on what is read back. What is written stays below them.
const MAX_SEGMENT_FILE: u64 = 8 << 20;
const MAX_BLOCK_FILE: u64 = 64 << 20;
const MAX_PAYLOAD: usize = 256 << 10;
const MAX_CELLS: usize = 4096;
const MAX_SCREEN_ROWS: usize = 1000;
const MAX_TITLE: usize = 4096;
/// Rows not yet written take at most this much memory.
const MAX_PENDING: usize = 1 << 20;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    pub dir: Option<PathBuf>,
    pub title: String,
}

/// The layout of a whole session: how its panes are split, which has the focus, and what each one was.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionLayout {
    pub root: Node,
    pub focus: u32,
    /// The id the next new pane gets.
    pub next_id: u32,
    pub panes: BTreeMap<u32, Layout>,
}

impl SessionLayout {
    pub fn single(id: u32, pane: Layout) -> SessionLayout {
        SessionLayout { root: Node::Pane(id), focus: id, next_id: id + 1, panes: BTreeMap::from([(id, pane)]) }
    }
}

/// One saved row, and how many times in a row it came.
#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    data: Vec<u8>,
    pub count: u32,
}

impl Record {
    pub fn row(&self) -> Row {
        decode_row(&self.data)
    }
}

/// What was saved of a session.
#[derive(Debug, Default)]
pub struct Saved {
    /// The rows that scrolled off, oldest first.
    pub history: Vec<Record>,
    /// The rows that were still on the screen, without those that are in `history` too.
    pub screen: Vec<Row>,
    pub layout: Option<Layout>,
}

pub struct Entry {
    pub name: String,
    pub running: bool,
    pub dir: Option<PathBuf>,
}

/// `$XDG_STATE_HOME/feet`, or `~/.local/state/feet`.
pub fn root() -> io::Result<PathBuf> {
    // The XDG specification says to ignore a relative path.
    let absolute = |name| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    absolute("XDG_STATE_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".local/state")))
        .map(|state| state.join("feet"))
        .ok_or_else(|| io::Error::other("neither XDG_STATE_HOME nor HOME is an absolute path"))
}

/// A session name is one plain file name, so it cannot lead anywhere else.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with(['.', '-'])
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn session_dir(root: &Path, name: &str) -> io::Result<PathBuf> {
    match valid_name(name) {
        true => Ok(root.join("sessions").join(name)),
        false => Err(io::Error::new(io::ErrorKind::InvalidInput, format!("bad session name {name:?}"))),
    }
}

/// Reads a session without changing anything: the pane that had the focus. What is damaged or missing is left
/// out.
pub fn load(root: &Path, name: &str) -> io::Result<Saved> {
    let dir = session_dir(root, name)?;
    let layout = read_layout(&dir.join("layout"))?;
    let id = match &layout {
        Some(layout) => layout.focus,
        None => pane_ids(&dir)?.first().copied().unwrap_or(0),
    };
    let pane = read_pane(&pane_dir(&dir, id))?;
    let info = layout.and_then(|mut l| l.panes.remove(&id));
    Ok(Saved { history: newest(pane.segments, MOST_ROWS), screen: pane.screen, layout: info })
}

/// What was saved of one pane of a session, without changing anything.
pub fn load_pane(root: &Path, name: &str, id: u32) -> io::Result<Saved> {
    let pane = read_pane(&pane_dir(&session_dir(root, name)?, id))?;
    Ok(Saved { history: newest(pane.segments, MOST_ROWS), screen: pane.screen, layout: None })
}

/// The saved layout of a session. When the file is damaged or missing but panes were saved, one is made that
/// shows them all side by side.
pub fn session_layout(root: &Path, name: &str) -> io::Result<Option<SessionLayout>> {
    Ok(read_or_rebuild(&session_dir(root, name)?)?.0)
}

fn pane_dir(session: &Path, id: u32) -> PathBuf {
    session.join("panes").join(id.to_string())
}

/// The ids of the panes that have a directory.
fn pane_ids(session: &Path) -> io::Result<Vec<u32>> {
    let entries = match fs::read_dir(session.join("panes")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut ids = Vec::new();
    for entry in entries {
        let name = entry?.file_name();
        let id = name.to_str().and_then(|n| n.parse::<u32>().ok().filter(|id| id.to_string() == n));
        ids.extend(id.filter(|&id| id < MAX_ID));
    }
    ids.sort_unstable();
    Ok(ids)
}

/// The layout, and whether it is the one that was written.
fn read_or_rebuild(session: &Path) -> io::Result<(Option<SessionLayout>, bool)> {
    if let Some(layout) = read_layout(&session.join("layout"))? {
        return Ok((Some(layout), true));
    }
    let mut held = Vec::new();
    for id in pane_ids(session)? {
        let pane = read_pane(&pane_dir(session, id))?;
        if !pane.screen.is_empty() || pane.segments.iter().any(|s| !s.records.is_empty()) {
            held.push(id);
        }
    }
    held.truncate(MAX_PANES);
    let Some((&first, rest)) = held.split_first() else { return Ok((None, false)) };
    let root =
        rest.iter().fold(Node::Pane(first), |tree, &id| Node::split(Axis::SideBySide, tree, Node::Pane(id)));
    let next_id = held.iter().max().map_or(0, |id| id + 1);
    let panes = held.iter().map(|&id| (id, Layout::default())).collect();
    Ok((Some(SessionLayout { root, focus: first, next_id, panes }), false))
}

pub fn list(root: &Path) -> io::Result<Vec<Entry>> {
    let entries = match fs::read_dir(root.join("sessions")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut sessions = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        if !valid_name(&name) || !entry.file_type()?.is_dir() {
            continue;
        }
        // A shared lock, so that two lists do not take each other for a running session.
        let running = File::open(entry.path().join("lock"))
            .is_ok_and(|lock| matches!(lock.try_lock_shared(), Err(TryLockError::WouldBlock)));
        let layout = read_layout(&entry.path().join("layout")).ok().flatten();
        let dir = layout.and_then(|mut l| l.panes.remove(&l.focus)?.dir);
        sessions.push(Entry { name, running, dir });
    }
    sessions.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(sessions)
}

/// Removes everything saved for a session that is not running.
pub fn wipe(root: &Path, name: &str) -> io::Result<()> {
    let dir = session_dir(root, name)?;
    if !dir.is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotFound, format!("no saved session {name:?}")));
    }
    let _lock = lock(&dir, name)?;
    fs::remove_dir_all(dir)?;
    forget_window(root, name)
}

// The windows that are open, each a file named after its session that holds its size: `WIDTH HEIGHT`.

fn window_file(root: &Path, name: &str) -> io::Result<PathBuf> {
    match valid_name(name) {
        true => Ok(root.join("windows").join(name)),
        false => Err(io::Error::new(io::ErrorKind::InvalidInput, format!("bad session name {name:?}"))),
    }
}

/// Notes that a window shows this session, at this size in the compositor's units.
pub fn save_window(root: &Path, name: &str, size: (u32, u32)) -> io::Result<()> {
    let path = window_file(root, name)?;
    make_dir(&root.join("windows"))?;
    // The name of the temporary file starts with a dot, which a session's name cannot.
    let temporary = root.join("windows").join(format!(".{name}"));
    let mut file = create_private(&temporary)?;
    writeln!(file, "{} {}", size.0, size.1)?;
    file.sync_all()?;
    fs::rename(&temporary, &path)?;
    sync_dir(&root.join("windows"))
}

pub fn forget_window(root: &Path, name: &str) -> io::Result<()> {
    remove(&window_file(root, name)?)
}

/// The size a window of this session had, if it is noted.
pub fn window_size(root: &Path, name: &str) -> Option<(u32, u32)> {
    let bytes = read_file(&window_file(root, name).ok()?, 32).ok()??;
    let (width, height) = std::str::from_utf8(&bytes).ok()?.trim_end().split_once(' ')?;
    let side = |s: &str| s.parse::<u32>().ok().filter(|n| (1..=16384).contains(n));
    Some((side(width)?, side(height)?))
}

/// The sessions that had a window open, in the order of their names.
pub fn windows(root: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(root.join("windows")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut names = Vec::new();
    for entry in entries {
        if let Ok(name) = entry?.file_name().into_string() {
            if valid_name(&name) {
                names.push(name);
            }
        }
    }
    names.sort();
    Ok(names)
}

fn lock(dir: &Path, name: &str) -> io::Result<File> {
    let path = dir.join("lock");
    let file = OpenOptions::new().read(true).append(true).create(true).mode(0o600).open(&path)?;
    file.set_permissions(Permissions::from_mode(0o600))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            Err(io::Error::new(io::ErrorKind::ResourceBusy, format!("session {name:?} is running")))
        }
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// The rows to show for saved history: a run of blank rows as one blank row, two identical rows as they were,
/// a longer run as the row followed by how many times it came.
pub fn restored(records: &[Record]) -> impl Iterator<Item = Row> + '_ {
    records.iter().flat_map(|record| {
        let mut row = record.row();
        let second = match record.count {
            _ if row.is_blank() => None,
            1 => None,
            2 => Some(row.clone()),
            count => {
                // The note goes on its own line, also after a row that wrapped.
                row.wraps = false;
                let dim = Style { attrs: DIM, ..Style::default() };
                Some(Row::plain(&format!("(repeated {count} times)"), dim))
            }
        };
        std::iter::once(row).chain(second)
    })
}

/// The last record in the segment being written, which a repeat of its row is counted onto.
struct Tail {
    data: Vec<u8>,
    check: u32,
    count: u32,
    /// Where its two count slots are, and which of them holds `count`.
    slots_at: u64,
    slot: u64,
}

struct Segment {
    number: u64,
    records: usize,
    bytes: u64,
}

/// A session opened for writing. It stays locked as long as this, or one of its panes, lives.
pub struct Session {
    dir: PathBuf,
    name: String,
    lock: Arc<File>,
    max_rows: usize,
    max_bytes: u64,
    /// What the layout file holds, so that it is not replaced by the same.
    written: Vec<u8>,
}

impl Session {
    /// Locks the session, creating it if need be.
    pub fn open(root: &Path, name: &str) -> io::Result<Session> {
        let dir = session_dir(root, name)?;
        for dir in [root, &root.join("sessions"), &dir, &dir.join("panes")] {
            make_dir(dir)?;
            fs::set_permissions(dir, Permissions::from_mode(0o700))?;
        }
        let lock = Arc::new(lock(&dir, name)?);
        remove(&dir.join("layout.tmp"))?;
        let name = name.to_string();
        Ok(Session { dir, name, lock, max_rows: MAX_ROWS, max_bytes: MAX_BYTES, written: Vec::new() })
    }

    /// The history limits of the panes opened from now on.
    pub fn set_limits(&mut self, rows: usize, bytes: u64) {
        (self.max_rows, self.max_bytes) = (rows.max(1), bytes);
    }

    /// The saved layout, as `session_layout` gives it. What is saved of panes that a good layout does not name
    /// is removed: nothing can show it any more.
    pub fn layout(&mut self) -> io::Result<Option<SessionLayout>> {
        let (layout, as_written) = read_or_rebuild(&self.dir)?;
        if let (Some(layout), true) = (&layout, as_written) {
            for id in pane_ids(&self.dir)? {
                if !layout.panes.contains_key(&id) {
                    self.remove_pane(id)?;
                }
            }
        }
        Ok(layout)
    }

    pub fn write_layout(&mut self, layout: &SessionLayout) -> io::Result<()> {
        write_layout_file(&self.dir, &mut self.written, layout)
    }

    pub fn remove_pane(&mut self, id: u32) -> io::Result<()> {
        match fs::remove_dir_all(pane_dir(&self.dir, id)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => sync_dir(&self.dir.join("panes")),
        }
    }

    /// Opens a pane for writing and returns what it holds. Damaged ends are cut off.
    pub fn pane(&self, id: u32) -> io::Result<(Store, Saved)> {
        let dir = pane_dir(&self.dir, id);
        make_dir(&dir)?;
        fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
        remove(&dir.join("screen.tmp"))?;
        let pane = read_pane(&dir)?;
        // What cannot be read as a segment holds no rows.
        for path in &pane.unreadable {
            remove(path)?;
        }

        let mut store = Store {
            session: self.dir.clone(),
            pane: dir,
            id,
            _lock: Arc::clone(&self.lock),
            max_rows: self.max_rows,
            max_bytes: self.max_bytes,
            segments: VecDeque::new(),
            open: None,
            tail: None,
            repeats: 0,
            pending: Vec::new(),
            pending_bytes: 0,
            next_row: pane.next_row,
            unsynced: false,
            dir_unsynced: false,
            screen: Vec::new(),
            layout: Vec::new(),
        };
        for segment in &pane.segments {
            let records = segment.records.len();
            store.segments.push_back(Segment { number: segment.number, records, bytes: segment.end });
        }
        // Rows go on in the last segment only if their numbers go on there.
        if let Some(last) = pane.segments.last() {
            let file = OpenOptions::new().write(true).open(store.segment_path(last.number))?;
            file.set_len(last.end)?;
            if last.next_row == pane.next_row {
                store.open = Some(file);
                store.tail = last.tail.as_ref().zip(last.records.last()).map(|(tail, record)| Tail {
                    data: record.data.clone(),
                    count: record.count,
                    ..*tail
                });
            }
        }
        let history = newest(pane.segments, self.max_rows);
        Ok((store, Saved { history, screen: pane.screen, layout: None }))
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

/// One pane opened for writing. Its session stays locked as long as this lives.
pub struct Store {
    session: PathBuf,
    pane: PathBuf,
    id: u32,
    _lock: Arc<File>,
    max_rows: usize,
    max_bytes: u64,
    segments: VecDeque<Segment>,
    /// The last of `segments`, if rows can still be added to it.
    open: Option<File>,
    tail: Option<Tail>,
    /// Pushed and not written yet: repeats of the tail, then new records.
    repeats: u32,
    pending: Vec<Record>,
    pending_bytes: usize,
    /// The number of the next row to be written.
    next_row: u64,
    unsynced: bool,
    dir_unsynced: bool,
    /// What the files hold, so that they are not replaced by the same.
    screen: Vec<u8>,
    layout: Vec<u8>,
}

impl Store {
    /// Opens a session that has one pane, creating it if need be, and returns what it holds.
    pub fn open(root: &Path, name: &str) -> io::Result<(Store, Saved)> {
        let mut session = Session::open(root, name)?;
        let layout = session.layout()?;
        let panes = layout.as_ref().map_or(0, |l| l.root.panes().len());
        if panes > 1 {
            let text =
                format!("session {name:?} has {panes} panes, which `run` cannot show; use `feet attach {name}`");
            return Err(io::Error::new(io::ErrorKind::Unsupported, text));
        }
        let id = layout.as_ref().map_or(0, |l| l.focus);
        let (store, mut saved) = session.pane(id)?;
        // A layout that had to be made up says nothing about the pane.
        saved.layout = read_layout(&store.session.join("layout"))?.and_then(|mut l| l.panes.remove(&id));
        Ok((store, saved))
    }

    /// The history limits from now on.
    pub fn set_limits(&mut self, rows: usize, bytes: u64) {
        (self.max_rows, self.max_bytes) = (rows.max(1), bytes);
    }

    fn segment_path(&self, number: u64) -> PathBuf {
        self.pane.join(format!("history.{number}"))
    }

    /// Adds a row that has left the screen. It is on its way to the disk after `flush`.
    pub fn push(&mut self, row: &Row) -> io::Result<()> {
        let data = encode_row(row);
        // A repeat of the row before is counted, not stored again. Only exact matches: same text, same style.
        let tail_takes_it =
            |tail: &Tail| tail.data == data && tail.count.checked_add(self.repeats).is_some_and(|n| n < u32::MAX);
        match self.pending.last_mut() {
            Some(last) if last.data == data && last.count < u32::MAX => last.count += 1,
            None if self.tail.as_ref().is_some_and(tail_takes_it) => self.repeats += 1,
            _ => {
                self.pending_bytes += data.len();
                self.pending.push(Record { data, count: 1 });
            }
        }
        match self.pending_bytes > MAX_PENDING {
            true => self.flush(),
            false => Ok(()),
        }
    }

    /// Hands everything pushed to the operating system: from then on it survives the end of feet.
    pub fn flush(&mut self) -> io::Result<()> {
        if self.repeats > 0 {
            if let (Some(file), Some(tail)) = (&self.open, &mut self.tail) {
                let count = tail.count + self.repeats;
                let slot = 1 - tail.slot;
                file.write_all_at(&count_slot(tail.check, count, slot), tail.slots_at + slot * SLOT as u64)?;
                (tail.count, tail.slot) = (count, slot);
                self.next_row += u64::from(self.repeats);
                self.unsynced = true;
            }
            self.repeats = 0;
        }
        for record in std::mem::take(&mut self.pending) {
            self.append(record)?;
        }
        self.pending_bytes = 0;
        Ok(())
    }

    fn append(&mut self, record: Record) -> io::Result<()> {
        // With low limits the segments are smaller, so that dropping the oldest one does not drop most.
        let (records, bytes) =
            (SEGMENT_RECORDS.min(self.max_rows / 10).max(1), SEGMENT_BYTES.min(self.max_bytes / 16));
        let full = self.segments.back().is_some_and(|s| s.records >= records || s.bytes >= bytes);
        if full || self.open.is_none() {
            self.start_segment()?;
        }
        let (Some(file), Some(segment)) = (&self.open, self.segments.back_mut()) else {
            return Err(io::Error::other("no segment to write to"));
        };
        let len = (record.data.len() as u32).to_le_bytes();
        let check = checksum(&[&len, &record.data]);
        let mut bytes = Vec::with_capacity(record.data.len() + 8 + 2 * SLOT);
        bytes.extend_from_slice(&len);
        bytes.extend_from_slice(&check.to_le_bytes());
        bytes.extend_from_slice(&record.data);
        let slots_at = segment.bytes + bytes.len() as u64;
        bytes.extend_from_slice(&count_slot(check, record.count, 0));
        bytes.extend_from_slice(&[0; SLOT]);
        file.write_all_at(&bytes, segment.bytes)?;
        segment.bytes += bytes.len() as u64;
        segment.records += 1;
        self.next_row += u64::from(record.count);
        self.tail = Some(Tail { data: record.data, check, count: record.count, slots_at, slot: 0 });
        self.unsynced = true;
        self.enforce_limits()
    }

    fn start_segment(&mut self) -> io::Result<()> {
        // The old segment is made durable before a newer one exists.
        if let Some(old) = self.open.take() {
            old.sync_data()?;
        }
        let number = self.segments.back().map_or(1, |s| s.number + 1);
        let file = create_private(&self.segment_path(number))?;
        let mut header = Vec::with_capacity(SEGMENT_HEADER);
        header.extend_from_slice(SEGMENT_MAGIC);
        header.extend_from_slice(&VERSION.to_le_bytes());
        header.extend_from_slice(&self.next_row.to_le_bytes());
        header.extend_from_slice(&checksum(&[&header]).to_le_bytes());
        file.write_all_at(&header, 0)?;
        self.open = Some(file);
        self.tail = None;
        self.segments.push_back(Segment { number, records: 0, bytes: SEGMENT_HEADER as u64 });
        self.dir_unsynced = true;
        Ok(())
    }

    fn enforce_limits(&mut self) -> io::Result<()> {
        while self.segments.len() > 1
            && (self.segments.iter().map(|s| s.records).sum::<usize>() > self.max_rows
                || self.segments.iter().map(|s| s.bytes).sum::<u64>() > self.max_bytes)
        {
            if let Some(oldest) = self.segments.pop_front() {
                remove(&self.segment_path(oldest.number))?;
                self.dir_unsynced = true;
            }
        }
        Ok(())
    }

    /// The history and the screen are erased, and that is on the disk when this returns.
    pub fn clear(&mut self) -> io::Result<()> {
        self.repeats = 0;
        self.pending.clear();
        self.pending_bytes = 0;
        self.open = None;
        self.tail = None;
        remove(&self.pane.join("screen"))?;
        remove(&self.pane.join("screen.tmp"))?;
        // Every file that is named like history, whether or not it could be read.
        for entry in fs::read_dir(&self.pane)? {
            let entry = entry?;
            if entry.file_name().as_bytes().starts_with(b"history.") {
                remove(&entry.path())?;
            }
        }
        sync_dir(&self.pane)?;
        self.segments.clear();
        self.screen.clear();
        self.unsynced = false;
        self.dir_unsynced = false;
        Ok(())
    }

    /// Replaces the snapshot of the rows that are on the screen and not in the history.
    pub fn write_screen(&mut self, rows: &[&Row]) -> io::Result<()> {
        self.flush()?;
        let rows = &rows[rows.len().saturating_sub(MAX_SCREEN_ROWS)..];
        let mut payload = Vec::new();
        payload.extend_from_slice(&self.next_row.to_le_bytes());
        payload.extend_from_slice(&(rows.len() as u32).to_le_bytes());
        for row in rows {
            put_bytes(&mut payload, &encode_row(row));
        }
        let block = block_of(SCREEN_MAGIC, VERSION, &payload);
        if block != self.screen {
            replace(&self.pane.join("screen"), &block)?;
            self.screen = block;
        }
        Ok(())
    }

    /// For a session whose only pane this is.
    pub fn write_layout(&mut self, layout: &Layout) -> io::Result<()> {
        let layout = SessionLayout::single(self.id, layout.clone());
        write_layout_file(&self.session, &mut self.layout, &layout)
    }

    pub fn needs_sync(&self) -> bool {
        self.unsynced || self.dir_unsynced
    }

    /// Makes the history survive a power cut.
    pub fn sync(&mut self) -> io::Result<()> {
        self.flush()?;
        if self.unsynced {
            if let Some(file) = &self.open {
                file.sync_data()?;
            }
            self.unsynced = false;
        }
        if self.dir_unsynced {
            sync_dir(&self.pane)?;
            self.dir_unsynced = false;
        }
        Ok(())
    }

    /// The history as it now is.
    pub fn history(&mut self) -> io::Result<Vec<Record>> {
        self.flush()?;
        Ok(newest(read_pane(&self.pane)?.segments, self.max_rows))
    }
}

// Files.

/// Creates `dir` and what is missing above it, one at a time: under a strict umask a new directory cannot hold
/// anything until its mode is set.
fn make_dir(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        make_dir(parent)?;
    }
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => fs::set_permissions(dir, Permissions::from_mode(0o700)),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        Err(e) => Err(e),
    }
}

/// A new, empty file only its owner can read, whatever the umask.
fn create_private(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    file.set_permissions(Permissions::from_mode(0o600))?;
    Ok(file)
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Atomically: a reader sees the old content or the new, also after a power cut.
fn replace(path: &Path, content: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension("tmp");
    let mut file = create_private(&temporary)?;
    file.write_all(content)?;
    file.sync_all()?;
    fs::rename(&temporary, path)?;
    path.parent().map_or(Ok(()), sync_dir)
}

/// The first `limit` bytes of a file; `None` if there is no such file.
fn read_file(path: &Path, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let file = match File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        file => file?,
    };
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

// Reading.

struct ReadSegment {
    number: u64,
    records: Vec<Record>,
    /// Where the last good record ends.
    end: u64,
    /// The number of the row after the last one here.
    next_row: u64,
    /// The last record's place, without its content.
    tail: Option<Tail>,
}

#[derive(Default)]
struct ReadPane {
    segments: Vec<ReadSegment>,
    unreadable: Vec<PathBuf>,
    screen: Vec<Row>,
    next_row: u64,
}

fn read_pane(dir: &Path) -> io::Result<ReadPane> {
    let mut pane = ReadPane::default();
    let mut numbers = Vec::new();
    match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(pane),
        entries => {
            for entry in entries? {
                let name = entry?.file_name();
                let number = name.to_str().and_then(|n| n.strip_prefix("history.")?.parse::<u64>().ok());
                // The last number is left free so that the next one exists.
                numbers.extend(number.filter(|&n| n < u64::MAX));
            }
        }
    }
    numbers.sort_unstable();
    for number in numbers {
        let path = dir.join(format!("history.{number}"));
        match read_file(&path, MAX_SEGMENT_FILE)?.and_then(|bytes| read_segment(number, &bytes)) {
            Some(segment) => pane.segments.push(segment),
            None => pane.unreadable.push(path),
        }
    }
    let history_end = pane.segments.last().map_or(0, |s| s.next_row);
    let (snapshot_next, mut screen) = read_screen(&dir.join("screen"))?.unwrap_or_default();
    // Rows that entered the history after the snapshot left the top of its screen.
    let moved_on = usize::try_from(history_end.saturating_sub(snapshot_next)).unwrap_or(usize::MAX);
    screen.drain(..moved_on.min(screen.len()));
    pane.screen = screen;
    pane.next_row = history_end.max(snapshot_next);
    Ok(pane)
}

/// `None` if the header is not one of a segment. Reading stops at the first record that is cut off or damaged.
fn read_segment(number: u64, bytes: &[u8]) -> Option<ReadSegment> {
    let mut input = Input(bytes);
    let header = input.take(SEGMENT_HEADER - 4)?;
    if input.u32()? != checksum(&[header]) {
        return None;
    }
    let mut header = Input(header);
    if header.take(4)? != SEGMENT_MAGIC || header.u32()? != VERSION {
        return None;
    }
    let first_row = header.u64()?;
    let mut segment =
        ReadSegment { number, records: Vec::new(), end: SEGMENT_HEADER as u64, next_row: first_row, tail: None };
    while let Some((record, mut tail)) = read_record(&mut input) {
        tail.slots_at = (bytes.len() - input.0.len() - 2 * SLOT) as u64;
        segment.end = (bytes.len() - input.0.len()) as u64;
        segment.next_row = segment.next_row.saturating_add(record.count.into());
        segment.records.push(record);
        segment.tail = Some(tail);
    }
    Some(segment)
}

fn read_record(input: &mut Input) -> Option<(Record, Tail)> {
    let len = input.u32()?;
    let check = input.u32()?;
    if len as usize > MAX_PAYLOAD {
        return None;
    }
    let data = input.take(len as usize)?;
    if check != checksum(&[&len.to_le_bytes(), data]) {
        return None;
    }
    let slots = input.take(2 * SLOT)?;
    let (count, slot) = (0..2u64)
        .filter_map(|slot| {
            let bytes = &slots[slot as usize * SLOT..][..SLOT];
            let count = Input(bytes).u32()?;
            (count > 0 && bytes == count_slot(check, count, slot)).then_some((count, slot))
        })
        .max()?;
    let tail = Tail { data: Vec::new(), check, count, slots_at: 0, slot };
    Some((Record { data: data.to_vec(), count }, tail))
}

fn count_slot(record_check: u32, count: u32, slot: u64) -> [u8; SLOT] {
    let check = checksum(&[&record_check.to_le_bytes(), &count.to_le_bytes(), &[slot as u8]]);
    let mut bytes = [0; SLOT];
    bytes[..4].copy_from_slice(&count.to_le_bytes());
    bytes[4..].copy_from_slice(&check.to_le_bytes());
    bytes
}

/// The newest `most` records.
fn newest(segments: Vec<ReadSegment>, most: usize) -> Vec<Record> {
    let total: usize = segments.iter().map(|s| s.records.len()).sum();
    segments.into_iter().flat_map(|s| s.records).skip(total.saturating_sub(most)).collect()
}

/// The number of the next history row at the time of the snapshot, and the snapshot's rows.
fn read_screen(path: &Path) -> io::Result<Option<(u64, Vec<Row>)>> {
    let Some(bytes) = read_file(path, MAX_BLOCK_FILE)? else { return Ok(None) };
    Ok(unblock_of(SCREEN_MAGIC, VERSION, &bytes).and_then(|payload| {
        let mut input = Input(payload);
        let next_row = input.u64()?;
        let count = (input.u32()? as usize).min(MAX_SCREEN_ROWS);
        let rows = (0..count).map(|_| input.bytes().map(decode_row)).collect::<Option<_>>()?;
        Some((next_row, rows))
    }))
}

fn write_layout_file(session: &Path, written: &mut Vec<u8>, layout: &SessionLayout) -> io::Result<()> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&layout.focus.to_le_bytes());
    payload.extend_from_slice(&layout.next_id.to_le_bytes());
    put_node(&mut payload, &layout.root, &layout.panes);
    let block = block_of(LAYOUT_MAGIC, LAYOUT_VERSION, &payload);
    if block != *written {
        replace(&session.join("layout"), &block)?;
        *written = block;
    }
    Ok(())
}

/// A pane is a 0, its id, directory and title; a split is a 1, its axis, its share and its two children.
fn put_node(out: &mut Vec<u8>, node: &Node, panes: &BTreeMap<u32, Layout>) {
    match node {
        Node::Pane(id) => {
            let pane = panes.get(id);
            out.push(0);
            out.extend_from_slice(&id.to_le_bytes());
            let dir = pane.and_then(|p| p.dir.as_deref());
            put_bytes(out, dir.map_or(&[], |d| d.as_os_str().as_bytes()));
            put_bytes(out, pane.map_or("", |p| &p.title).as_bytes());
        }
        Node::Split { axis, share, children } => {
            out.extend_from_slice(&[1, u8::from(*axis == Axis::Stacked)]);
            out.extend_from_slice(&share.to_le_bytes());
            put_node(out, &children.0, panes);
            put_node(out, &children.1, panes);
        }
    }
}

fn read_node(input: &mut Input, panes: &mut BTreeMap<u32, Layout>, depth: usize) -> Option<Node> {
    match input.take(1)?[0] {
        0 => {
            let id = input.u32()?;
            let pane = read_pane_info(input)?;
            let fresh = id < MAX_ID && panes.len() < MAX_PANES && panes.insert(id, pane).is_none();
            fresh.then_some(Node::Pane(id))
        }
        1 if depth < MAX_PANES => {
            let axis = match input.take(1)?[0] {
                0 => Axis::SideBySide,
                1 => Axis::Stacked,
                _ => return None,
            };
            let share = u16::from_le_bytes(input.array()?);
            let first = read_node(input, panes, depth + 1)?;
            let second = read_node(input, panes, depth + 1)?;
            Some(Node::Split { axis, share, children: Box::new((first, second)) })
        }
        _ => None,
    }
}

fn read_pane_info(input: &mut Input) -> Option<Layout> {
    let dir = PathBuf::from(std::ffi::OsString::from_vec(input.bytes()?.to_vec()));
    let title = String::from_utf8_lossy(input.bytes()?);
    Some(Layout {
        dir: dir.is_absolute().then_some(dir),
        title: title.chars().filter(|c| !c.is_control()).take(MAX_TITLE).collect(),
    })
}

fn read_layout(path: &Path) -> io::Result<Option<SessionLayout>> {
    let Some(bytes) = read_file(path, MAX_BLOCK_FILE)? else { return Ok(None) };
    Ok(parse_layout(&bytes))
}

fn parse_layout(bytes: &[u8]) -> Option<SessionLayout> {
    if let Some(payload) = unblock_of(LAYOUT_MAGIC, 1, bytes) {
        // Version 1: one pane, number 0.
        let mut input = Input(payload);
        let one = (input.u32()?, input.u32()?) == (1, 0);
        return one.then_some(SessionLayout::single(0, read_pane_info(&mut input)?));
    }
    let mut input = Input(unblock_of(LAYOUT_MAGIC, LAYOUT_VERSION, bytes)?);
    let (focus, next_id) = (input.u32()?, input.u32()?);
    let mut panes = BTreeMap::new();
    let root = read_node(&mut input, &mut panes, 0)?;
    let past_all = panes.keys().next_back()? + 1;
    let focus = if panes.contains_key(&focus) { focus } else { root.panes()[0] };
    Some(SessionLayout { root, focus, next_id: next_id.clamp(past_all, MAX_ID), panes })
}

// Encoding.

/// FNV-1a. It finds torn and damaged data; it is no protection against someone who edits the files.
fn checksum(parts: &[&[u8]]) -> u32 {
    parts.iter().copied().flatten().fold(0x811c_9dc5, |h, &b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193))
}

/// A whole file: magic, version, length, checksum, payload.
fn block_of(magic: &[u8; 4], version: u32, payload: &[u8]) -> Vec<u8> {
    let len = (payload.len() as u32).to_le_bytes();
    let mut out = Vec::with_capacity(payload.len() + 16);
    out.extend_from_slice(magic);
    out.extend_from_slice(&version.to_le_bytes());
    out.extend_from_slice(&len);
    out.extend_from_slice(&checksum(&[&len, payload]).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn unblock_of<'a>(magic: &[u8; 4], version: u32, bytes: &'a [u8]) -> Option<&'a [u8]> {
    let mut input = Input(bytes);
    if input.take(4)? != magic || input.u32()? != version {
        return None;
    }
    let len = input.u32()?;
    let check = input.u32()?;
    let payload = input.take(len as usize)?;
    (check == checksum(&[&len.to_le_bytes(), payload])).then_some(payload)
}

pub(crate) fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// Bytes still to be read. Every read says no rather than going past the end.
pub(crate) struct Input<'a>(pub(crate) &'a [u8]);

impl<'a> Input<'a> {
    pub(crate) fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(taken)
    }

    pub(crate) fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    pub(crate) fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    pub(crate) fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_le_bytes)
    }

    /// A length and that many bytes.
    pub(crate) fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()?;
        self.take(len as usize)
    }
}

fn color_code(color: Color) -> u32 {
    match color {
        Color::Default => 0,
        Color::Index(i) => 1 << 24 | u32::from(i),
        Color::Rgb(r, g, b) => 2 << 24 | u32::from_be_bytes([0, r, g, b]),
    }
}

fn color(code: u32) -> Color {
    let [kind, r, g, b] = code.to_be_bytes();
    match kind {
        1 => Color::Index(b),
        2 => Color::Rgb(r, g, b),
        _ => Color::Default,
    }
}

/// A flag byte (1: wraps), then runs of one style: foreground, background, attributes, text. Blank cells at the
/// end are left out, and equal rows give equal bytes.
pub(crate) fn encode_row(row: &Row) -> Vec<u8> {
    let mut out = vec![u8::from(row.wraps)];
    let cells = row.trimmed();
    let cells = &cells[..cells.len().min(MAX_CELLS)];
    let mut run: Option<(Style, String)> = None;
    let end_run = |run: Option<(Style, String)>, out: &mut Vec<u8>| {
        if let Some((style, text)) = run {
            out.extend_from_slice(&color_code(style.fg).to_le_bytes());
            out.extend_from_slice(&color_code(style.bg).to_le_bytes());
            out.extend_from_slice(&style.attrs.to_le_bytes());
            put_bytes(out, text.as_bytes());
        }
    };
    for cell in cells.iter().filter(|c| c.ch != SPACER) {
        if run.as_ref().is_none_or(|(style, _)| *style != cell.style) {
            end_run(run.replace((cell.style, String::new())), &mut out);
        }
        if let Some((_, text)) = &mut run {
            text.push(cell.ch);
            text.push_str(cell.marks.as_deref().unwrap_or(""));
        }
    }
    end_run(run, &mut out);
    out
}

/// Takes any bytes. No control character gets into a cell: restored rows are written to a real terminal.
pub(crate) fn decode_row(data: &[u8]) -> Row {
    let mut input = Input(data);
    let mut row = Row { wraps: input.take(1).is_some_and(|f| f[0] & 1 != 0), ..Row::default() };
    while let Some((style, text)) = read_run(&mut input) {
        for c in String::from_utf8_lossy(text).chars() {
            if row.cells.len() >= MAX_CELLS {
                return row;
            }
            let c = if c.is_control() { char::REPLACEMENT_CHARACTER } else { c };
            match width(c) {
                // A combining character belongs to the character before it.
                0 => {
                    if let Some(cell) = row.cells.iter_mut().rev().find(|cell| cell.ch != SPACER) {
                        cell.add_mark(c);
                    }
                }
                wide => {
                    row.cells.push(Cell::new(c, style));
                    if wide == 2 {
                        row.cells.push(Cell::new(SPACER, style));
                    }
                }
            }
        }
    }
    row
}

fn read_run<'a>(input: &mut Input<'a>) -> Option<(Style, &'a [u8])> {
    let fg = color(input.u32()?);
    let bg = color(input.u32()?);
    let attrs = u16::from_le_bytes(input.array()?);
    Some((Style { fg, bg, attrs }, input.bytes()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layout_from_before_there_were_splits_is_still_read() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        put_bytes(&mut payload, b"/old/place");
        put_bytes(&mut payload, b"old title");
        let want = Layout { dir: Some("/old/place".into()), title: "old title".into() };
        assert_eq!(parse_layout(&block_of(LAYOUT_MAGIC, 1, &payload)), Some(SessionLayout::single(0, want)));
    }

    #[test]
    fn a_tree_of_panes_reads_back_and_nonsense_is_refused() {
        let root =
            Node::split(Axis::SideBySide, Node::Pane(3), Node::split(Axis::Stacked, Node::Pane(5), Node::Pane(9)));
        let panes = BTreeMap::from([
            (3, Layout { dir: Some("/a".into()), title: "one".into() }),
            (5, Layout::default()),
            (9, Layout { dir: None, title: "three".into() }),
        ]);
        let layout = SessionLayout { root, focus: 5, next_id: 12, panes };
        let mut payload = Vec::new();
        payload.extend_from_slice(&layout.focus.to_le_bytes());
        payload.extend_from_slice(&layout.next_id.to_le_bytes());
        put_node(&mut payload, &layout.root, &layout.panes);
        assert_eq!(parse_layout(&block_of(LAYOUT_MAGIC, 2, &payload)), Some(layout));
        // Cut anywhere, or nested without end, or with one pane twice: refused, never a panic.
        for len in 0..payload.len() {
            assert_eq!(parse_layout(&block_of(LAYOUT_MAGIC, 2, &payload[..len])), None, "{len}");
        }
        let mut deep = vec![0; 8];
        for _ in 0..100_000 {
            deep.extend_from_slice(&[1, 0, 0, 128]);
        }
        assert_eq!(parse_layout(&block_of(LAYOUT_MAGIC, 2, &deep)), None);
        let twice = Node::split(Axis::Stacked, Node::Pane(1), Node::Pane(1));
        let mut payload = vec![0; 8];
        put_node(&mut payload, &twice, &BTreeMap::new());
        assert_eq!(parse_layout(&block_of(LAYOUT_MAGIC, 2, &payload)), None);
    }
}
