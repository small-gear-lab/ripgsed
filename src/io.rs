//! Record reading and output. No script syntax handling.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::mem::ManuallyDrop;
use std::os::fd::FromRawFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::Fatal;
use crate::stream::ChunkReader;

/// How much is read at a time: large enough to keep system calls rare, small enough to stay in
/// cache. With `-u` input is read a byte at a time so that nothing is taken past the last record.
const BLOCK: usize = 256 * 1024;

/// File descriptor 0, which is never closed by this handle.
struct StdinFile(ManuallyDrop<File>);

impl Read for StdinFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Seek for StdinFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}

/// Standard input as it is read: one chunked source shared by the input stream and by
/// `R /dev/stdin`, so they see one stream. It reads file descriptor 0 directly and remembers
/// the offset it started at, so that the offset can be put back at the end
/// (see `restore_stdin_offset`).
struct StdinState {
    source: ChunkedSource<StdinFile>,
    /// The offset of descriptor 0 when reading began; `None` for pipes and terminals.
    start: Option<u64>,
}

thread_local! {
    static STDIN: RefCell<Option<StdinState>> = const { RefCell::new(None) };
}

fn with_stdin<T>(f: impl FnOnce(&mut StdinState) -> T, unbuffered: bool, separator: u8) -> T {
    STDIN.with(|cell| {
        let mut slot = cell.borrow_mut();
        let state = slot.get_or_insert_with(|| {
            // SAFETY: descriptor 0 is owned by the process; ManuallyDrop keeps it open.
            let mut file = StdinFile(ManuallyDrop::new(unsafe { File::from_raw_fd(0) }));
            #[allow(clippy::seek_from_current)]
            let start = file.seek(SeekFrom::Current(0)).ok();
            StdinState {
                source: ChunkedSource::new(file, separator, if unbuffered { 1 } else { BLOCK }),
                start,
            }
        });
        f(state)
    })
}

/// Reads one separator-terminated record from standard input.
pub fn stdin_record(separator: u8, unbuffered: bool) -> io::Result<Option<Record>> {
    with_stdin(|s| s.source.next_record(), unbuffered, separator)
}

/// Like `stdin_record`, reading the record into `body` (which is cleared first).
fn stdin_record_into(body: Vec<u8>, separator: u8, unbuffered: bool) -> io::Result<Option<Record>> {
    with_stdin(|s| s.source.next_record_into(body), unbuffered, separator)
}

/// Takes back `n` bytes of records that were read ahead but not used (the record looked at
/// to find out whether the current one is the last).
fn stdin_unconsume(n: u64) {
    STDIN.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            state.source.consumed = state.source.consumed.saturating_sub(n);
        }
    });
}

/// Puts the file offset of standard input where the last record sed used ends, as GNU sed
/// does when it quits early, so that the next process reads what sed left. It does nothing
/// for pipes and terminals.
pub fn restore_stdin_offset() {
    STDIN.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            if let Some(start) = state.start {
                let target = start + state.source.consumed;
                let _ = state.source.reader_mut().seek(SeekFrom::Start(target));
            }
        }
    });
}

/// Records out of a chunked byte stream. `consumed` counts the bytes of the records handed out.
pub struct ChunkedSource<R: Read> {
    reader: ChunkReader<R>,
    separator: u8,
    chunk: Vec<u8>,
    pos: usize,
    pub consumed: u64,
}

impl<R: Read> ChunkedSource<R> {
    pub fn new(reader: R, separator: u8, block: usize) -> Self {
        ChunkedSource {
            reader: ChunkReader::new(reader, separator, block),
            separator,
            chunk: Vec::new(),
            pos: 0,
            consumed: 0,
        }
    }

    pub fn reader_mut(&mut self) -> &mut R {
        self.reader.get_mut()
    }

    /// Says that the reader is a regular file (see `ChunkReader::set_regular`).
    pub fn set_regular(&mut self) {
        self.reader.set_regular();
    }

    /// The next record, or `None` at the end of the input.
    pub fn next_record(&mut self) -> io::Result<Option<Record>> {
        self.next_record_into(Vec::new())
    }

    /// Skips up to `n` records without building them; returns how many there were. What it costs is what it skips,
    /// not the size of the chunk it is in: a few records are found one by one, and many are counted a window at a time.
    pub fn skip_records(&mut self, n: u64) -> io::Result<u64> {
        /// The bytes that are counted at once when many records are skipped.
        const WINDOW: usize = 1 << 16;
        /// The number of records up to which their ends are found one by one.
        const FEW: u64 = 256;
        let mut done = 0u64;
        while done < n {
            if self.pos >= self.chunk.len() {
                match self.reader.next_chunk()? {
                    Some(chunk) => {
                        let done = std::mem::replace(&mut self.chunk, chunk.data);
                        self.reader.recycle(done);
                        self.pos = 0;
                    }
                    None => break,
                }
                continue;
            }
            let rest = &self.chunk[self.pos..];
            let want = n - done;
            let mut off = 0usize;
            if want <= FEW {
                let mut found = 0;
                while found < want {
                    match crate::search::memchr(self.separator, &rest[off..]) {
                        Some(i) => {
                            off += i + 1;
                            found += 1;
                        }
                        None => break,
                    }
                }
                if found < want {
                    // Not that many in this chunk: all of it goes, and a last record that has no terminator is one.
                    off = rest.len();
                    done += found + u64::from(rest.last() != Some(&self.separator));
                } else {
                    done = n;
                }
            } else {
                while off < rest.len() && done < n {
                    let window = &rest[off..(off + WINDOW).min(rest.len())];
                    let at_end = off + window.len() == rest.len();
                    let separators = crate::search::count(self.separator, window) as u64;
                    let records =
                        separators + u64::from(at_end && window.last() != Some(&self.separator));
                    if records <= n - done {
                        done += records;
                        off += window.len();
                    } else {
                        // Enough in this window: the ends of the records that are wanted, one by one.
                        let mut inside = 0;
                        for _ in 0..n - done {
                            inside += crate::search::memchr(self.separator, &window[inside..])
                                .expect("counted")
                                + 1;
                        }
                        done = n;
                        off += inside;
                    }
                }
            }
            self.pos += off;
            self.consumed += off as u64;
        }
        Ok(done)
    }

    /// The next record, stored in `body` (cleared first, its capacity reused).
    pub fn next_record_into(&mut self, mut body: Vec<u8>) -> io::Result<Option<Record>> {
        Ok(self
            .next_into(&mut body)?
            .map(|terminated| Record { body, terminated }))
    }

    /// The next record, stored in `body` (cleared first, its capacity reused): `None` at the end of the input, and
    /// otherwise whether the record ends with a terminator. Nothing but that is returned, so a record that is held
    /// where it was read is not moved.
    #[inline]
    pub fn next_into(&mut self, body: &mut Vec<u8>) -> io::Result<Option<bool>> {
        body.clear();
        loop {
            if self.pos < self.chunk.len() {
                let rest = &self.chunk[self.pos..];
                let (used, terminated) = match crate::search::memchr(self.separator, rest) {
                    Some(i) => {
                        body.extend_from_slice(&rest[..i]);
                        (i + 1, true)
                    }
                    None => {
                        body.extend_from_slice(rest);
                        (rest.len(), false)
                    }
                };
                self.pos += used;
                self.consumed += used as u64;
                return Ok(Some(terminated));
            }
            match self.reader.next_chunk()? {
                Some(chunk) => {
                    let done = std::mem::replace(&mut self.chunk, chunk.data);
                    self.reader.recycle(done);
                    self.pos = 0;
                }
                None => return Ok(None),
            }
        }
    }
}

/// Set before `main` if file descriptor 1 was closed when the process started (Rust
/// reopens closed standard descriptors on `/dev/null`).
pub static STDOUT_WAS_CLOSED: AtomicBool = AtomicBool::new(false);
/// Descriptor 0 was closed when the program started (Rust's start-up opens /dev/null in its place).
pub static STDIN_WAS_CLOSED: AtomicBool = AtomicBool::new(false);

/// One input record: the body without its terminator, and whether the
/// terminator was present. A missing final terminator is preserved.
#[derive(Debug, PartialEq, Eq)]
pub struct Record {
    pub body: Vec<u8>,
    pub terminated: bool,
}

/// Reads one record terminated by `separator`. Returns `None` at end of input.
pub fn read_record<R: BufRead + ?Sized>(
    reader: &mut R,
    separator: u8,
) -> io::Result<Option<Record>> {
    let mut body = Vec::new();
    let n = reader.read_until(separator, &mut body)?;
    if n == 0 {
        return Ok(None);
    }
    let terminated = body.last() == Some(&separator);
    if terminated {
        body.pop();
    }
    Ok(Some(Record { body, terminated }))
}

/// A record together with where it came from.
#[derive(Debug)]
pub struct Fetched {
    pub record: Record,
    /// The first record of a file (the first file included).
    pub new_file: bool,
    pub file_name: Rc<str>,
}

/// A source of input records with one record of lookahead (for `$`).
pub trait RecordSource {
    fn next_record(&mut self) -> Result<Option<Fetched>, Fatal>;
    /// Skips up to `n` records (fewer at the end of the input); returns how many were skipped.
    /// Sources that cannot skip cheaply skip none.
    fn skip_records(&mut self, _n: u64) -> Result<u64, Fatal> {
        Ok(0)
    }
    /// Hands back a buffer the caller is done with, to be reused for a later record.
    fn recycle(&mut self, _buf: Vec<u8>) {}
    /// How many records follow the one last returned, up to `cap`: of all input, or of its file when
    /// `separate` is set. Looks ahead as far as it has to, and no further.
    fn records_after(&mut self, separate: bool, cap: usize) -> Result<usize, Fatal>;
    /// Whether the record last returned is the last one: of all input, or of
    /// its file when `separate` is set.
    fn is_last(&mut self, separate: bool) -> Result<bool, Fatal> {
        Ok(self.records_after(separate, 1)? == 0)
    }
}

/// The input files of a run, read as one continuous stream of records.
///
/// A file that cannot be opened is reported as `PROGRAM: can't read NAME: reason`
/// and skipped; reading continues with the next file and `had_open_error` is set
/// (exit status 2). A missing final terminator ends a record, so it never joins
/// the first record of the next file.
enum Source {
    Chunked(Box<ChunkedSource<File>>),
    Stdin,
}

pub struct FileInputs {
    names: std::vec::IntoIter<String>,
    current: Option<(Source, Rc<str>)>,
    /// The records read ahead of time (one for `$`, more for `$-N`), and whether each starts a new file.
    peeked: std::collections::VecDeque<Fetched>,
    /// The one record that was read ahead for `$` and is held where it was read, without going through `peeked`: its body,
    /// whether it ends with a terminator, and whether it starts a file (it is of the file being read). Moving a
    /// whole `Fetched` into the queue and out of it at every line costs more than the work on the record. Only
    /// held when `peeked` is empty; `unhold` puts it at the front of `peeked`.
    held: bool,
    held_body: Vec<u8>,
    held_terminated: bool,
    held_new_file: bool,
    /// A buffer for the next record (see `RecordSource::recycle`).
    spare: Vec<u8>,
    started_file: bool,
    separator: u8,
    program: String,
    pub had_open_error: bool,
    /// `-i`: only regular files can be edited; anything else is an error (exit status 4).
    in_place: bool,
    follow_symlinks: bool,
    /// An error that stops the run at the next read (exit status 4).
    fatal: Option<Fatal>,
    /// A read error on an input (reported, then reading continues): exit status 4.
    pub had_read_error: bool,
    pub had_edit_error: bool,
    /// `-u`: read standard input without read-ahead.
    unbuffered: bool,
}

impl FileInputs {
    /// `names` are file names; `-` is standard input. An empty list reads standard input.
    pub fn new(mut names: Vec<String>, separator: u8, program: &str) -> Self {
        if names.is_empty() {
            names.push("-".to_string());
        }
        FileInputs {
            names: names.into_iter(),
            current: None,
            peeked: std::collections::VecDeque::new(),
            held: false,
            held_body: Vec::new(),
            held_terminated: false,
            held_new_file: false,
            spare: Vec::new(),
            started_file: false,
            separator,
            program: program.to_string(),
            had_open_error: false,
            in_place: false,
            follow_symlinks: false,
            fatal: None,
            had_read_error: false,
            had_edit_error: false,
            unbuffered: false,
        }
    }

    /// Call when the run is over: gives back a record that was only looked at, so that the
    /// offset left on standard input is exact.
    pub fn finish(&mut self) {
        self.unhold();
        for p in self.peeked.drain(..) {
            if &*p.file_name == "-" {
                stdin_unconsume((p.record.body.len() + usize::from(p.record.terminated)) as u64);
            }
        }
    }

    pub fn in_place(mut self, yes: bool) -> Self {
        self.in_place = yes;
        self
    }

    pub fn follow_symlinks(mut self, yes: bool) -> Self {
        self.follow_symlinks = yes;
        self
    }

    pub fn unbuffered(mut self, yes: bool) -> Self {
        self.unbuffered = yes;
        self
    }

    fn open_next(&mut self) -> bool {
        for name in self.names.by_ref() {
            if name == "-" && !self.in_place {
                self.current = Some((Source::Stdin, Rc::from("-")));
                self.started_file = false;
                return true;
            }
            // With --follow-symlinks every input file (not only an in-place one) is resolved first:
            // the resolved path is what is opened and what `F` and the diagnostics name.
            let given = name.clone();
            let name = if self.follow_symlinks {
                match follow_link_chain(std::path::Path::new(&name)) {
                    Ok(resolved) => resolved.to_string_lossy().into_owned(),
                    Err(FollowError::Link(shown, e)) => {
                        self.fatal = Some(Fatal::new(
                            format!("couldn't readlink {}: {}", shown.display(), strerror(&e)),
                            4,
                        ));
                        return false;
                    }
                    Err(FollowError::Loop(e)) => {
                        self.fatal = Some(Fatal::new(
                            format!("couldn't follow symlink {}: {}", name, strerror(&e)),
                            4,
                        ));
                        return false;
                    }
                }
            } else {
                name
            };
            match File::open(os_path(&name)) {
                Ok(f) => {
                    // The opened file is what is checked, so that an unreadable one is reported
                    // as unreadable first, as GNU sed does.
                    if self.in_place {
                        if let Ok(m) = f.metadata() {
                            if !m.is_file() {
                                let why = if std::io::IsTerminal::is_terminal(&f) {
                                    "is a terminal"
                                } else {
                                    "not a regular file"
                                };
                                self.fatal =
                                    Some(Fatal::new(format!("couldn't edit {}: {}", name, why), 4));
                                return false;
                            }
                        }
                    }
                    let regular = f.metadata().is_ok_and(|m| m.is_file());
                    let mut source = ChunkedSource::new(f, self.separator, BLOCK);
                    if regular {
                        source.set_regular();
                    }
                    self.current =
                        Some((Source::Chunked(Box::new(source)), Rc::from(name.as_str())));
                    self.started_file = false;
                    return true;
                }
                Err(e) => {
                    crate::cli::eprint_message(&format!(
                        "{}: can't read {}: {}",
                        self.program,
                        given,
                        strerror(&e)
                    ));
                    self.had_open_error = true;
                }
            }
        }
        false
    }

    /// Reads the next record of the input, opening the next file when the one being read is done. A read
    /// error stops the run, unless `lookahead` is set: GNU sed does not notice an error while it only looks
    /// for the end of the input. `None` at the end of the input.
    fn read_one(&mut self, lookahead: bool) -> Result<Option<Fetched>, Fatal> {
        loop {
            if self.current.is_none() && !self.open_next() {
                return match self.fatal.take() {
                    Some(f) => Err(f),
                    None => Ok(None),
                };
            }
            let (source, name) = self.current.as_mut().unwrap();
            let read = match source {
                Source::Chunked(source) => source.next_record_into(std::mem::take(&mut self.spare)),
                Source::Stdin => stdin_record_into(
                    std::mem::take(&mut self.spare),
                    self.separator,
                    self.unbuffered,
                ),
            };
            match read {
                Ok(Some(record)) => {
                    let new_file = !self.started_file;
                    self.started_file = true;
                    return Ok(Some(Fetched {
                        record,
                        new_file,
                        file_name: name.clone(),
                    }));
                }
                Ok(None) => self.current = None,
                Err(e) => {
                    if lookahead {
                        self.current = None;
                        continue;
                    }
                    return Err(Fatal::new(
                        format!("read error on {}: {}", display_name(name), strerror(&e)),
                        4,
                    ));
                }
            }
        }
    }

    /// The name of the file that the held record is of: the one being read.
    #[inline(always)]
    fn held_name(&self) -> Rc<str> {
        self.current
            .as_ref()
            .map_or_else(|| Rc::from("-"), |(_, name)| name.clone())
    }

    /// Puts the held record, if there is one, in front of the queue.
    fn unhold(&mut self) {
        if self.held {
            self.held = false;
            let file_name = self.held_name();
            self.peeked.push_front(Fetched {
                record: Record {
                    body: std::mem::take(&mut self.held_body),
                    terminated: self.held_terminated,
                },
                new_file: self.held_new_file,
                file_name,
            });
        }
    }

    /// The one record of lookahead of `$`: reads the next record of the file being read, if there is one, and holds it
    /// where it is (nothing is held or queued when this is called). Gives whether it starts a file; at the end of the
    /// file, or at an error (which only shows once sed reads on), the file is left and `None` is given.
    #[inline(always)]
    fn hold_one(&mut self) -> Option<bool> {
        let (source, _) = self.current.as_mut()?;
        if self.held_body.capacity() == 0 {
            std::mem::swap(&mut self.held_body, &mut self.spare);
        }
        let read = match source {
            Source::Chunked(source) => source.next_into(&mut self.held_body),
            Source::Stdin => {
                match stdin_record_into(
                    std::mem::take(&mut self.held_body),
                    self.separator,
                    self.unbuffered,
                ) {
                    Ok(Some(record)) => {
                        self.held_body = record.body;
                        Ok(Some(record.terminated))
                    }
                    Ok(None) => Ok(None),
                    Err(e) => Err(e),
                }
            }
        };
        match read {
            Ok(Some(terminated)) => {
                let new_file = !self.started_file;
                self.started_file = true;
                self.held_terminated = terminated;
                self.held_new_file = new_file;
                self.held = true;
                Some(new_file)
            }
            Ok(None) | Err(_) => {
                self.current = None;
                None
            }
        }
    }

    /// Reads the next record of the file being read, if there is one, and holds it; gives whether it starts a file.
    /// At the end of the file, or at an error (which only shows once sed reads on), the file is left and `None` is
    /// given: the next file is not opened.
    #[inline(always)]
    fn hold_from_current(&mut self) -> Option<bool> {
        let (source, name) = self.current.as_mut()?;
        let read = match source {
            Source::Chunked(source) => source.next_record_into(std::mem::take(&mut self.spare)),
            Source::Stdin => stdin_record_into(
                std::mem::take(&mut self.spare),
                self.separator,
                self.unbuffered,
            ),
        };
        match read {
            Ok(Some(record)) => {
                let new_file = !self.started_file;
                self.started_file = true;
                self.peeked.push_back(Fetched {
                    record,
                    new_file,
                    file_name: name.clone(),
                });
                Some(new_file)
            }
            Ok(None) | Err(_) => {
                self.current = None;
                None
            }
        }
    }

    /// Reads ahead until `count` records are held (fewer at the end of the input).
    fn fill_to(&mut self, count: usize, lookahead: bool) -> Result<(), Fatal> {
        while self.peeked.len() < count {
            match self.read_one(lookahead)? {
                Some(fetched) => self.peeked.push_back(fetched),
                None => break,
            }
        }
        Ok(())
    }
}

impl RecordSource for FileInputs {
    #[inline]
    fn next_record(&mut self) -> Result<Option<Fetched>, Fatal> {
        if self.held {
            self.held = false;
            let file_name = self.held_name();
            return Ok(Some(Fetched {
                record: Record {
                    body: std::mem::take(&mut self.held_body),
                    terminated: self.held_terminated,
                },
                new_file: self.held_new_file,
                file_name,
            }));
        }
        if let Some(fetched) = self.peeked.pop_front() {
            return Ok(Some(fetched));
        }
        self.read_one(false)
    }

    fn skip_records(&mut self, mut n: u64) -> Result<u64, Fatal> {
        self.unhold();
        let mut done = 0;
        while n > 0 && self.peeked.pop_front().is_some() {
            done += 1;
            n -= 1;
        }
        while n > 0 {
            if self.current.is_none() && !self.open_next() {
                return match self.fatal.take() {
                    Some(f) => Err(f),
                    None => Ok(done),
                };
            }
            let (source, name) = self.current.as_mut().unwrap();
            let skipped = match source {
                Source::Chunked(source) => source.skip_records(n),
                Source::Stdin => with_stdin(
                    |s| s.source.skip_records(n),
                    self.unbuffered,
                    self.separator,
                ),
            };
            match skipped {
                Ok(k) => {
                    done += k;
                    n -= k;
                    if k > 0 {
                        self.started_file = true;
                    }
                    if n > 0 {
                        self.current = None;
                    }
                }
                Err(e) => {
                    return Err(Fatal::new(
                        format!("read error on {}: {}", display_name(name), strerror(&e)),
                        4,
                    ));
                }
            }
        }
        Ok(done)
    }

    fn recycle(&mut self, buf: Vec<u8>) {
        if buf.capacity() > self.spare.capacity() && buf.capacity() <= 1 << 20 {
            self.spare = buf;
        }
    }

    fn records_after(&mut self, separate: bool, cap: usize) -> Result<usize, Fatal> {
        if cap != 1 {
            self.unhold();
        }
        if !separate {
            if self.held {
                return Ok(1);
            }
            if self.peeked.len() < cap {
                // One record of lookahead (`$`) is read from the file being read; only when it has no more is the
                // next file opened, which `fill_to` does.
                if cap == 1 && self.peeked.is_empty() && self.hold_one().is_some() {
                    return Ok(1);
                }
                self.fill_to(cap, true)?;
            }
            return Ok(self.peeked.len().min(cap));
        }
        // (`$` with `-s`: one record is held, and it is of this file unless it starts the next one.)
        if cap == 1 {
            if self.held {
                return Ok(usize::from(!self.held_new_file));
            }
            if let Some(front) = self.peeked.front() {
                return Ok(usize::from(!front.new_file));
            }
            // Nothing is held: the next record of this file, if there is one, is read and held now. (The next file is not
            // opened: only the current one matters.)
            return Ok(match self.hold_one() {
                Some(new_file) => usize::from(!new_file),
                None => 0,
            });
        }
        loop {
            // The records read ahead that are of the file being read: a record that starts a file is of the next one.
            let same = self.peeked.iter().take_while(|p| !p.new_file).count();
            if same >= cap || same < self.peeked.len() {
                return Ok(same.min(cap));
            }
            // Only the current file matters: the next one is not opened (nor its errors found)
            // before sed gets there.
            if self.hold_from_current().is_none() {
                return Ok(same);
            }
        }
    }
}

/// A single in-memory reader as a record source, for tests.
pub struct ReaderSource<R: BufRead> {
    reader: R,
    separator: u8,
    first: bool,
    peeked: std::collections::VecDeque<Record>,
}

impl<R: BufRead> ReaderSource<R> {
    pub fn new(reader: R, separator: u8) -> Self {
        ReaderSource {
            reader,
            separator,
            first: true,
            peeked: std::collections::VecDeque::new(),
        }
    }

    fn fill_to(&mut self, count: usize) -> Result<(), Fatal> {
        while self.peeked.len() < count {
            match read_record(&mut self.reader, self.separator)
                .map_err(|e| Fatal::new(strerror(&e), 4))?
            {
                Some(record) => self.peeked.push_back(record),
                None => break,
            }
        }
        Ok(())
    }
}

impl<R: BufRead> RecordSource for ReaderSource<R> {
    fn next_record(&mut self) -> Result<Option<Fetched>, Fatal> {
        self.fill_to(1)?;
        let new_file = self.first;
        self.first = false;
        Ok(self.peeked.pop_front().map(|record| Fetched {
            record,
            new_file,
            file_name: Rc::from("-"),
        }))
    }

    fn records_after(&mut self, _separate: bool, cap: usize) -> Result<usize, Fatal> {
        self.fill_to(cap)?;
        Ok(self.peeked.len().min(cap))
    }
}

/// The last `records` records of a file that can be searched, read from its end: the bytes from the start of the
/// first of them to the end of the file. The file is read from the offset `from` on (standard input may have been
/// read from already), and the position of the file is not moved. `None` if the file is not a regular file, has
/// less than `min_bytes` after `from`, or nothing; the whole of what is after `from` if it has fewer records.
/// Nothing but the blocks at the end is read.
pub fn read_tail(
    file: &File,
    separator: u8,
    records: u64,
    min_bytes: u64,
    from: u64,
) -> io::Result<Option<Vec<u8>>> {
    let meta = file.metadata()?;
    let len = meta.len();
    if !meta.is_file() || len <= from || len - from < min_bytes || records == 0 {
        return Ok(None);
    }
    Ok(Some(scan_tail(file, len, separator, records, from)?.0))
}

/// The first `head` records and the last `tail` records of a file that can be searched, one after the other, when
/// there are more than that: the bytes of the first ones from the offset `from` (see `read_tail`), then those of the
/// last ones, which start after the end of the first ones. Nothing else is read. `None` when it does not apply:
/// the file is not a regular file, or is small, or the records are not more than the two ends hold (what would be
/// between them is nothing, and the usual run is as good).
pub fn read_head_tail(
    file: &File,
    separator: u8,
    head: u64,
    tail: u64,
    min_bytes: u64,
    from: u64,
) -> io::Result<Option<Vec<u8>>> {
    use std::os::unix::fs::FileExt;
    const BLOCK: u64 = 1 << 16;
    let meta = file.metadata()?;
    let len = meta.len();
    if !meta.is_file() || len <= from || len - from < min_bytes || head == 0 || tail == 0 {
        return Ok(None);
    }
    // The end of the first `head` records: after the `head`th separator.
    let mut pos = from;
    let mut found = 0u64;
    let end_of_head = 'search: loop {
        if pos >= len {
            return Ok(None);
        }
        let n = BLOCK.min(len - pos);
        let mut block = vec![0u8; n as usize];
        file.read_exact_at(&mut block, pos)?;
        let mut at = 0;
        while let Some(i) = crate::search::memchr(separator, &block[at..]) {
            at += i + 1;
            found += 1;
            if found == head {
                break 'search pos + at as u64;
            }
        }
        pos += n;
    };
    // The last `tail` records, which must start after them: a file that has not as many more is the usual run's.
    let (window, enough) = scan_tail(file, len, separator, tail, end_of_head)?;
    if !enough {
        return Ok(None);
    }
    let mut both = vec![0u8; (end_of_head - from) as usize];
    file.read_exact_at(&mut both, from)?;
    both.extend_from_slice(&window);
    Ok(Some(both))
}

/// The bytes from the start of the last `records` records of a file, whose length is `len`, to its end, and whether
/// there were that many after `lower` (if not, they are all that is after it). The blocks are read from the end of
/// the file backwards, without moving the position of the file.
fn scan_tail(
    file: &File,
    len: u64,
    separator: u8,
    records: u64,
    lower: u64,
) -> io::Result<(Vec<u8>, bool)> {
    use std::os::unix::fs::FileExt;
    const BLOCK: u64 = 1 << 16;
    // The blocks from the end of the file backwards, and where the window starts in the last one read.
    let mut blocks: Vec<Vec<u8>> = Vec::new();
    let mut pos = len;
    let mut found = 0u64;
    let mut start_in_block = 0usize;
    let mut enough = false;
    'blocks: while pos > lower {
        let n = BLOCK.min(pos - lower);
        pos -= n;
        let mut block = vec![0u8; n as usize];
        file.read_exact_at(&mut block, pos)?;
        let mut end = block.len();
        // The separator that ends the last record does not start another one.
        if blocks.is_empty() && block[end - 1] == separator {
            end -= 1;
        }
        while let Some(i) = crate::search::memrchr(separator, &block[..end]) {
            found += 1;
            if found == records {
                start_in_block = i + 1;
                enough = true;
                blocks.push(block);
                break 'blocks;
            }
            end = i;
        }
        blocks.push(block);
    }
    // (Nothing after `lower`: no block was read, and there is no window.)
    if blocks.is_empty() {
        return Ok((Vec::new(), false));
    }
    let mut window =
        Vec::with_capacity(blocks.iter().map(Vec::len).sum::<usize>() - start_in_block);
    window.extend_from_slice(&blocks.last().expect("a block")[start_in_block..]);
    for block in blocks.iter().rev().skip(1) {
        window.extend_from_slice(block);
    }
    Ok((window, enough))
}

/// A record source that ends after `left` records, as if the input did: what is not read is not asked of the input
/// (see `analysis::head_limit`).
pub struct Limited<'a, S: RecordSource + ?Sized> {
    inner: &'a mut S,
    left: u64,
}

impl<'a, S: RecordSource + ?Sized> Limited<'a, S> {
    pub fn new(inner: &'a mut S, records: u64) -> Self {
        Limited {
            inner,
            left: records,
        }
    }
}

impl<S: RecordSource + ?Sized> RecordSource for Limited<'_, S> {
    fn next_record(&mut self) -> Result<Option<Fetched>, Fatal> {
        if self.left == 0 {
            return Ok(None);
        }
        let fetched = self.inner.next_record()?;
        if fetched.is_some() {
            self.left -= 1;
        }
        Ok(fetched)
    }

    fn skip_records(&mut self, n: u64) -> Result<u64, Fatal> {
        let skipped = self.inner.skip_records(n.min(self.left))?;
        self.left -= skipped;
        Ok(skipped)
    }

    fn recycle(&mut self, buf: Vec<u8>) {
        self.inner.recycle(buf);
    }

    fn records_after(&mut self, separate: bool, cap: usize) -> Result<usize, Fatal> {
        let after = self.inner.records_after(separate, cap)?;
        Ok(after.min(usize::try_from(self.left).unwrap_or(usize::MAX)))
    }
}

/// The records of a window read from the end of a file (see `read_tail`) as a record source.
pub struct TailSource {
    data: Vec<u8>,
    pos: usize,
    separator: u8,
    name: Rc<str>,
    /// How many records the window holds, and how many were handed out.
    records: usize,
    consumed: usize,
    spare: Vec<u8>,
}

impl TailSource {
    pub fn new(data: Vec<u8>, separator: u8, name: &str) -> TailSource {
        let terminated = data.last() == Some(&separator);
        let records =
            crate::search::count(separator, &data) + usize::from(!data.is_empty() && !terminated);
        TailSource {
            data,
            pos: 0,
            separator,
            name: Rc::from(name),
            records,
            consumed: 0,
            spare: Vec::new(),
        }
    }
}

impl RecordSource for TailSource {
    fn next_record(&mut self) -> Result<Option<Fetched>, Fatal> {
        if self.pos >= self.data.len() {
            return Ok(None);
        }
        let rest = &self.data[self.pos..];
        let (len, used, terminated) = match crate::search::memchr(self.separator, rest) {
            Some(i) => (i, i + 1, true),
            None => (rest.len(), rest.len(), false),
        };
        let mut body = std::mem::take(&mut self.spare);
        body.clear();
        body.extend_from_slice(&rest[..len]);
        self.pos += used;
        let new_file = self.consumed == 0;
        self.consumed += 1;
        Ok(Some(Fetched {
            record: Record { body, terminated },
            new_file,
            file_name: self.name.clone(),
        }))
    }

    fn recycle(&mut self, buf: Vec<u8>) {
        self.spare = buf;
    }

    fn records_after(&mut self, _separate: bool, cap: usize) -> Result<usize, Fatal> {
        Ok((self.records - self.consumed).min(cap))
    }
}

/// `ELOOP`, "Too many levels of symbolic links": 40 on Linux, 62 on macOS and the BSDs (the other
/// numbers this file uses, 9, 21, 22 and 28, are the same on all of them).
#[cfg(target_os = "linux")]
const ELOOP: i32 = 40;
#[cfg(not(target_os = "linux"))]
const ELOOP: i32 = 62;

/// The operating system's message for an I/O error, without Rust's ` (os error N)` suffix.
pub fn strerror(e: &io::Error) -> String {
    let text = e.to_string();
    match text.find(" (os error") {
        Some(i) => text[..i].to_string(),
        None => text,
    }
}

/// Output stream that writes records and remembers a missing final newline.
///
/// When a record without a terminator is written and more output follows on
/// the same stream, the missing terminator is added first, as GNU sed does.
pub struct Output {
    inner: Rc<RefCell<Box<dyn Write>>>,
    separator: u8,
    missing_separator: bool,
    pub name: String,
}

impl Output {
    pub fn new(inner: Box<dyn Write>, separator: u8, name: &str) -> Self {
        Output {
            inner: Rc::new(RefCell::new(inner)),
            separator,
            missing_separator: false,
            name: name.to_string(),
        }
    }

    /// Another output onto the same stream with its own missing-newline state, like
    /// `w /dev/stdout` next to the normal output.
    pub fn alias(&self) -> Output {
        Output {
            inner: self.inner.clone(),
            separator: self.separator,
            missing_separator: false,
            name: self.name.clone(),
        }
    }

    /// Ends a line that was written without its terminator, if there is one (`q` does this).
    pub fn finish_line(&mut self) -> io::Result<()> {
        self.fix_missing()
    }

    fn fix_missing(&mut self) -> io::Result<()> {
        if self.missing_separator {
            self.inner.borrow_mut().write_all(&[self.separator])?;
            self.missing_separator = false;
        }
        Ok(())
    }

    pub fn write_record(&mut self, body: &[u8], terminated: bool) -> io::Result<()> {
        self.fix_missing()?;
        self.inner.borrow_mut().write_all(body)?;
        if terminated {
            self.inner.borrow_mut().write_all(&[self.separator])?;
        } else {
            self.missing_separator = true;
        }
        Ok(())
    }

    /// Writes bytes as they are (text of `a`, `i`, `c`, file contents), after
    /// restoring a missing terminator.
    pub fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.fix_missing()?;
        self.inner.borrow_mut().write_all(bytes)
    }

    /// Writes bytes without restoring a missing terminator first: the `--debug` trace goes
    /// to standard output beside the output, and does not complete an unterminated line.
    pub fn write_unchecked(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.inner.borrow_mut().write_all(bytes)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.inner.borrow_mut().flush()
    }

    /// Whether the last record written had no terminator (it gets one if more output follows).
    pub fn ends_unterminated(&self) -> bool {
        self.missing_separator
    }

    /// Declares that the previous output ended without a terminator, as another writer left it.
    pub fn set_unterminated(&mut self, yes: bool) {
        self.missing_separator = yes;
    }
}
/// The bytes the files named by `w` got in a chunk, by file name (see `Outputs::capturing`).
type Captured = Vec<(Vec<u8>, Rc<RefCell<Vec<u8>>>)>;

/// Every output the script writes to: standard output, standard error, and the
/// files named by `w`, `W`, and `s///w` (created or truncated before the first
/// input line is read, and shared by all commands that name the same file).
pub struct Outputs {
    /// The real standard output (`w /dev/stdout` always writes here).
    pub stdout: Output,
    /// `w /dev/stdout`: the same stream, with its own missing-newline state.
    stdout_alias: Output,
    stderr: Option<Output>,
    files: HashMap<Vec<u8>, Output>,
    separator: u8,
    in_place: Option<InPlaceFile>,
    /// Flush after every record (`-u`).
    pub unbuffered: bool,
    /// When the outputs are those of one chunk of a parallel run: what the files named by `w` got, in the
    /// order they were opened. The files are not opened then; the run puts the bytes in them in order.
    captured: Option<Captured>,
}

/// The file being edited in place: output goes to a temporary file that
/// replaces the original when the file is finished.
struct InPlaceFile {
    output: Output,
    original: std::path::PathBuf,
    temp: std::path::PathBuf,
}

impl Outputs {
    pub fn new(stdout: Box<dyn Write>, separator: u8) -> Self {
        let stdout = Output::new(stdout, separator, "stdout");
        Outputs {
            stdout_alias: stdout.alias(),
            stdout,
            stderr: None,
            files: HashMap::new(),
            separator,
            in_place: None,
            unbuffered: false,
            captured: None,
        }
    }

    /// The outputs of one chunk of a parallel run: the files named by `w` are kept in memory
    /// (see `take_captured`).
    pub fn capturing(stdout: Box<dyn Write>, separator: u8) -> Self {
        let mut outputs = Outputs::new(stdout, separator);
        outputs.captured = Some(Vec::new());
        outputs
    }

    /// What the files named by `w` got in a chunk, with whether each ends without a terminator.
    pub fn take_captured(&mut self) -> Vec<(Vec<u8>, Vec<u8>, bool)> {
        let captured = self.captured.take().unwrap_or_default();
        let mut taken = Vec::new();
        for (name, buffer) in captured {
            let unterminated = self
                .files
                .get(&name)
                .is_some_and(|out| out.ends_unterminated());
            let bytes = std::mem::take(&mut *buffer.borrow_mut());
            if !bytes.is_empty() || unterminated {
                taken.push((name, bytes, unterminated));
            }
        }
        taken
    }

    /// Where the script's normal output goes: the file being edited in place, or standard output.
    pub fn main(&mut self) -> &mut Output {
        match self.in_place.as_mut() {
            Some(f) => &mut f.output,
            None => &mut self.stdout,
        }
    }

    pub fn is_in_place(&self) -> bool {
        self.in_place.is_some()
    }

    /// Starts editing `path` in place: creates the temporary file next to it.
    pub fn begin_in_place(&mut self, path: &str, follow_symlinks: bool) -> Result<(), Fatal> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut original = std::path::PathBuf::from(path);
        if follow_symlinks {
            if let Ok(resolved) = follow_link_chain(&original) {
                original = resolved;
            }
        }
        let dir = match original.parent() {
            Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
            _ => std::path::PathBuf::from("."),
        };
        let pid = std::process::id();
        for attempt in 0..1000u32 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let mut n = (u64::from(pid) << 32) ^ u64::from(nanos) ^ (u64::from(attempt) << 8);
            let alphabet = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
            let mut name = String::from("sed");
            for _ in 0..6 {
                name.push(alphabet[(n % 62) as usize] as char);
                n /= 62;
                n ^= n << 7;
            }
            let temp = dir.join(name);
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)
            {
                Ok(file) => {
                    // Taken when the file is opened, as GNU sed does, so they are the same if the
                    // original goes away during the run.
                    take_attributes(&original, &file, &temp);
                    let output =
                        Output::new(Box::new(io::BufWriter::new(file)), self.separator, path);
                    self.in_place = Some(InPlaceFile {
                        output,
                        original,
                        temp,
                    });
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(Fatal::new(
                        format!(
                            "couldn't open temporary file {}: {}",
                            temp.display(),
                            strerror(&e)
                        ),
                        4,
                    ));
                }
            }
        }
        Err(Fatal::new("couldn't open temporary file", 4))
    }

    /// Gives up the file being edited after a fatal error: the temporary file is removed and the
    /// original stays as it was.
    pub fn abort_in_place(&mut self) {
        if let Some(file) = self.in_place.take() {
            drop(file.output);
            let _ = std::fs::remove_file(&file.temp);
        }
    }

    /// Finishes the file being edited: flushes the temporary file, keeps a backup
    /// when `backup_suffix` is given, and moves the temporary file over the original.
    pub fn finish_in_place(&mut self, backup_suffix: Option<&str>) -> Result<(), Fatal> {
        let Some(mut file) = self.in_place.take() else {
            return Ok(());
        };
        file.output
            .flush()
            .map_err(|e| write_error(&file.output.name, &e))?;
        drop(file.output);
        let rename_error = |name: &std::path::Path, e: io::Error| {
            Fatal::new(
                format!("cannot rename {}: {}", name.display(), strerror(&e)),
                4,
            )
        };
        if let Some(suffix) = backup_suffix.filter(|s| !s.is_empty()) {
            // A `*` stands for the input file name exactly as it was given (with its directory);
            // without one the suffix is appended. The result is relative to the working directory.
            use std::os::unix::ffi::{OsStrExt, OsStringExt};
            let path = file.original.as_os_str().as_bytes();
            let suffix = suffix.as_bytes();
            let backup_name: Vec<u8> = if suffix.contains(&b'*') {
                let mut out = Vec::new();
                for &b in suffix {
                    if b == b'*' {
                        out.extend_from_slice(path);
                    } else {
                        out.push(b);
                    }
                }
                out
            } else {
                [path, suffix].concat()
            };
            let backup = std::path::PathBuf::from(std::ffi::OsString::from_vec(backup_name));
            if let Err(e) = std::fs::rename(&file.original, &backup) {
                let _ = std::fs::remove_file(&file.temp);
                return Err(rename_error(&file.original, e));
            }
        }
        std::fs::rename(&file.temp, &file.original).map_err(|e| rename_error(&file.temp, e))
    }

    /// Opens (truncating) the file named `name`, unless it is `/dev/stdout` or `/dev/stderr`.
    pub fn open(&mut self, name: &[u8]) -> Result<(), Fatal> {
        match name {
            b"/dev/stdout" => Ok(()),
            b"/dev/stderr" => {
                if self.stderr.is_none() {
                    self.stderr = Some(Output::new(
                        Box::new(io::stderr()),
                        self.separator,
                        "stderr",
                    ));
                }
                Ok(())
            }
            _ => {
                if self.files.contains_key(name) {
                    return Ok(());
                }
                let path = String::from_utf8_lossy(name).into_owned();
                if let Some(captured) = self.captured.as_mut() {
                    let buffer = Rc::new(RefCell::new(Vec::new()));
                    captured.push((name.to_vec(), buffer.clone()));
                    self.files.insert(
                        name.to_vec(),
                        Output::new(Box::new(SharedBuffer(buffer)), self.separator, &path),
                    );
                    return Ok(());
                }
                match File::create(bytes_path(name)) {
                    Ok(f) => {
                        self.files.insert(
                            name.to_vec(),
                            Output::new(Box::new(io::BufWriter::new(f)), self.separator, &path),
                        );
                        Ok(())
                    }
                    Err(e) => Err(Fatal::new(
                        format!("couldn't open file {}: {}", path, strerror(&e)),
                        4,
                    )),
                }
            }
        }
    }

    /// The output a `w`-style file name stands for.
    pub fn get(&mut self, name: &[u8]) -> &mut Output {
        match name {
            b"/dev/stdout" => &mut self.stdout_alias,
            b"/dev/stderr" => self.stderr.as_mut().expect("opened before use"),
            _ => self.files.get_mut(name).expect("opened before use"),
        }
    }

    pub fn flush_all(&mut self) -> Result<(), Fatal> {
        let mut result = self.stdout.flush().map_err(|e| flush_error("stdout", &e));
        // A file being edited in place was finished or given up before this is called.
        debug_assert!(self.in_place.is_none());
        if let Some(s) = self.stderr.as_mut() {
            let _ = s.flush();
        }
        for out in self.files.values_mut() {
            if let Err(e) = out.flush() {
                if result.is_ok() {
                    // GNU sed does not know the name of a file it fails to flush.
                    result = Err(flush_error("<unknown>", &e));
                }
            }
        }
        if result.is_ok() && !stdout_is_open() {
            result = Err(Fatal::new("couldn't close stdout: Bad file descriptor", 4));
        }
        result
    }
}

/// Gives the temporary file the owner, the group, the permissions and the POSIX ACL of the file it
/// will replace, in that order and before anything is written to it, as GNU sed 4.9 does (measured):
/// - a user who cannot give the file to its owner still gives it its group, if a member of it;
/// - writing to the file then drops the set-user-ID and set-group-ID bits as the kernel sees fit,
///   so root keeps them, and so does anyone for an empty result.
fn take_attributes(original: &std::path::Path, file: &File, temp: &std::path::Path) {
    use std::os::unix::fs::{MetadataExt, fchown};
    let Ok(meta) = std::fs::metadata(original) else {
        return;
    };
    if fchown(file, Some(meta.uid()), Some(meta.gid())).is_err() {
        let _ = fchown(file, None, Some(meta.gid()));
    }
    #[cfg(target_os = "linux")]
    if let Err(e) = acl::copy(original, file) {
        crate::cli::eprint_message(&format!(
            "{}: preserving permissions for '{}': {}",
            crate::cli::program_name(),
            temp.display(),
            strerror(&e)
        ));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = temp;
    // After the ACL, so that the group bits (the mask of an ACL) never stand for the group alone.
    let _ = file.set_permissions(meta.permissions());
}

/// The POSIX access ACL, as the extended attribute the kernel keeps it in.
#[cfg(target_os = "linux")]
mod acl {
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    const ACCESS: &[u8] = b"system.posix_acl_access\0";
    /// `XATTR_SIZE_MAX`: no value is longer.
    const LONGEST: usize = 65536;

    unsafe extern "C" {
        fn getxattr(path: *const u8, name: *const u8, value: *mut u8, size: usize) -> isize;
        fn fsetxattr(fd: i32, name: *const u8, value: *const u8, size: usize, flags: i32) -> i32;
        fn fremovexattr(fd: i32, name: *const u8) -> i32;
    }

    /// The ACL of `path`, following links; `None` without one, or where there are none.
    fn read(path: &std::path::Path) -> Option<Vec<u8>> {
        let mut path = path.as_os_str().as_bytes().to_vec();
        path.push(0);
        // SAFETY: both strings end with a NUL; a size of 0 only asks for the length.
        let length = unsafe { getxattr(path.as_ptr(), ACCESS.as_ptr(), std::ptr::null_mut(), 0) };
        let mut value = vec![0; usize::try_from(length).ok()?.min(LONGEST)];
        // SAFETY: both strings end with a NUL, and the buffer is as long as it says.
        let length = unsafe {
            getxattr(
                path.as_ptr(),
                ACCESS.as_ptr(),
                value.as_mut_ptr(),
                value.len(),
            )
        };
        value.truncate(usize::try_from(length).ok()?);
        Some(value)
    }

    /// Gives `file` the ACL of `original`. Without one, takes away what `file` got from the
    /// default ACL of its directory.
    pub fn copy(original: &std::path::Path, file: &File) -> io::Result<()> {
        match read(original) {
            Some(value) => {
                // SAFETY: the name ends with a NUL, and the value is as long as it says.
                let status = unsafe {
                    fsetxattr(
                        file.as_raw_fd(),
                        ACCESS.as_ptr(),
                        value.as_ptr(),
                        value.len(),
                        0,
                    )
                };
                if status != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            None => {
                // SAFETY: the name ends with a NUL. It fails when there is nothing to remove.
                unsafe { fremovexattr(file.as_raw_fd(), ACCESS.as_ptr()) };
            }
        }
        Ok(())
    }
}

unsafe extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

/// Whether file descriptor 1 was open when the process started (Rust ignores writes to a
/// closed stdout, so this is checked before `main`).
fn stdout_is_open() -> bool {
    !STDOUT_WAS_CLOSED.load(Ordering::Relaxed)
}

/// Whether `fd` is a closed descriptor.
pub fn fd_is_closed(fd: i32) -> bool {
    const F_GETFD: i32 = 1;
    // SAFETY: F_GETFD only queries the descriptor flags.
    unsafe { fcntl(fd, F_GETFD) == -1 }
}

fn flush_error(name: &str, e: &io::Error) -> Fatal {
    if e.raw_os_error() == Some(9) {
        return Fatal::new(format!("couldn't close {name}: {}", strerror(e)), 4);
    }
    Fatal::new(format!("couldn't flush {name}: {}", strerror(e)), 4)
}

pub fn write_error(name: &str, e: &io::Error) -> Fatal {
    Fatal::new(
        format!("couldn't write 1 item to {}: {}", name, strerror(e)),
        4,
    )
}

/// How GNU sed names an input in its read errors: standard input is `stdin`, not `-`.
pub fn display_name(name: &str) -> &str {
    if name == "-" { "stdin" } else { name }
}

/// Follows a chain of symbolic links one link at a time, as `--follow-symlinks` does: a
/// relative target is joined to the directory part of the link as written (no
/// canonicalization). The error carries the path whose link could not be read.
pub fn follow_link_chain(path: &std::path::Path) -> Result<std::path::PathBuf, FollowError> {
    let mut current = path.to_path_buf();
    let mut followed = 0;
    loop {
        match std::fs::read_link(&current) {
            Ok(target) => {
                // At most 40 links are followed, as the kernel does.
                if followed == 40 {
                    return Err(FollowError::Loop(io::Error::from_raw_os_error(ELOOP)));
                }
                followed += 1;
                current = if target.is_absolute() {
                    target
                } else {
                    join_link_target(&current, &target, followed > 1)
                };
            }
            Err(e) if e.raw_os_error() == Some(22) => return Ok(current),
            Err(e) => return Err(FollowError::Link(current, e)),
        }
    }
}

/// Set by `--glibc-compat`: the quirks of GNU sed that are bugs are reproduced (D10).
pub static GLIBC_COMPAT: AtomicBool = AtomicBool::new(false);

/// The path a relative link target names: the directory part of the link as written (up to
/// and including its last slash) followed by the target. GNU sed keeps the result in a buffer
/// that does not grow with it: a result longer than the buffer is cut, and the cut path is what
/// is read next (not the first one, which the buffer is made for). Only with `--glibc-compat`:
/// by default the whole path is used. The buffer holds 121 bytes, or 185 when the directory part is longer than
/// that, or just the directory part when that is longer still.
fn join_link_target(
    link: &std::path::Path,
    target: &std::path::Path,
    bounded: bool,
) -> std::path::PathBuf {
    let bounded = bounded && GLIBC_COMPAT.load(std::sync::atomic::Ordering::Relaxed);
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let link = link.as_os_str().as_bytes();
    let dir_len = link.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
    let mut joined = link[..dir_len].to_vec();
    joined.extend_from_slice(target.as_os_str().as_bytes());
    let capacity = match dir_len {
        0..=121 => 121,
        122..=185 => 185,
        n => n,
    };
    if bounded {
        joined.truncate(capacity);
    }
    std::path::PathBuf::from(std::ffi::OsString::from_vec(joined))
}

/// Why a chain of symbolic links could not be followed.
pub enum FollowError {
    /// The link at this path could not be read.
    Link(std::path::PathBuf, io::Error),
    /// The chain is longer than the system allows.
    Loop(io::Error),
}

/// A file name given on the command line, as the path it stands for.
pub fn os_path(name: &str) -> std::path::PathBuf {
    use std::os::unix::ffi::OsStringExt;
    std::path::PathBuf::from(std::ffi::OsString::from_vec(crate::cli::argument_bytes(
        name,
    )))
}

/// A file name from the script, as the path it stands for.
pub fn bytes_path(name: &[u8]) -> std::path::PathBuf {
    use std::os::unix::ffi::OsStrExt;
    std::path::PathBuf::from(std::ffi::OsStr::from_bytes(name))
}

/// An output sink that several `Output`s can share and that the caller can read back.
pub struct SharedBuffer(pub Rc<RefCell<Vec<u8>>>);

impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_records_and_keeps_missing_terminator() {
        let mut input: &[u8] = b"a\n\nlast";
        let r = |i: &mut &[u8]| read_record(i, b'\n').unwrap();
        assert_eq!(
            r(&mut input),
            Some(Record {
                body: b"a".to_vec(),
                terminated: true
            })
        );
        assert_eq!(
            r(&mut input),
            Some(Record {
                body: Vec::new(),
                terminated: true
            })
        );
        assert_eq!(
            r(&mut input),
            Some(Record {
                body: b"last".to_vec(),
                terminated: false
            })
        );
        assert_eq!(r(&mut input), None);
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ripgsed-io-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Skipping records first uses up the record that was only looked at, then goes on over
    /// the end of a file into the next one.
    #[test]
    fn skipping_takes_the_looked_at_record_and_crosses_files() {
        let dir = temp_dir("skip");
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::write(&a, "a1\na2\na3\n").unwrap();
        std::fs::write(&b, "b1\nb2\nb3\n").unwrap();
        let names = vec![
            a.to_string_lossy().into_owned(),
            b.to_string_lossy().into_owned(),
        ];
        let mut input = FileInputs::new(names, b'\n', "sed");
        assert_eq!(input.next_record().unwrap().unwrap().record.body, b"a1");
        assert!(!input.is_last(false).unwrap());
        assert_eq!(input.skip_records(3).unwrap(), 3);
        assert_eq!(input.next_record().unwrap().unwrap().record.body, b"b2");
        // More than is left: what there is.
        assert_eq!(input.skip_records(10).unwrap(), 1);
        assert!(input.next_record().unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file that goes away is reported while skipping, and the rest is skipped on.
    #[test]
    fn skipping_reports_a_missing_file() {
        let dir = temp_dir("skip-missing");
        let a = dir.join("a");
        std::fs::write(&a, "a1\na2\n").unwrap();
        let names = vec![
            a.to_string_lossy().into_owned(),
            dir.join("nosuch").to_string_lossy().into_owned(),
        ];
        let mut input = FileInputs::new(names, b'\n', "sed");
        assert_eq!(input.skip_records(5).unwrap(), 2);
        assert!(input.had_open_error);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn error_texts() {
        assert_eq!(
            strerror(&io::Error::from_raw_os_error(2)),
            "No such file or directory"
        );
        assert_eq!(
            strerror(&io::Error::other("a plain message")),
            "a plain message"
        );
        assert_eq!(
            flush_error("stdout", &io::Error::from_raw_os_error(9)).message,
            "couldn't close stdout: Bad file descriptor"
        );
        assert_eq!(
            flush_error("stdout", &io::Error::from_raw_os_error(28)).message,
            "couldn't flush stdout: No space left on device"
        );
    }

    #[test]
    fn a_file_that_cannot_be_created_stops_the_run() {
        let mut outputs = Outputs::new(Box::new(io::sink()), b'\n');
        let error = outputs.open(b"/nonexistent-directory/out").unwrap_err();
        assert_eq!(error.status, 4);
        assert_eq!(
            error.message,
            "couldn't open file /nonexistent-directory/out: No such file or directory"
        );
        assert!(outputs.open(b"/dev/stdout").is_ok() && outputs.open(b"/dev/stderr").is_ok());
    }

    #[test]
    fn lookahead_knows_the_last_record() {
        let mut src = ReaderSource::new(&b"a\nb\n"[..], b'\n');
        assert!(src.next_record().unwrap().is_some());
        assert!(!src.is_last(false).unwrap());
        assert!(src.next_record().unwrap().is_some());
        assert!(src.is_last(false).unwrap());
    }

    /// What `next_record` gives from the position that `skip_records` stopped at, and how many it skipped.
    fn after_skipping(data: &[u8], separator: u8, block: usize, skip: u64) -> (u64, Vec<Record>) {
        let mut source = ChunkedSource::new(data, separator, block);
        let skipped = source.skip_records(skip).unwrap();
        let mut rest = Vec::new();
        while let Some(record) = source.next_record().unwrap() {
            rest.push(record);
        }
        (skipped, rest)
    }

    #[test]
    fn skipping_records_is_the_same_as_reading_them() {
        for separator in [b'\n', 0u8] {
            for terminated in [true, false] {
                for count in [0usize, 1, 2, 5, 40, 300] {
                    let mut data = Vec::new();
                    for i in 0..count {
                        // (Records of different lengths, and empty ones, so that block ends fall anywhere.)
                        data.extend(std::iter::repeat_n(b'a' + (i % 26) as u8, i % 7));
                        if i + 1 < count || terminated {
                            data.push(separator);
                        }
                    }
                    for block in [1usize, 2, 3, 7, 64, 100_000] {
                        for skip in (0..=count as u64 + 3).chain([70_000, 1_000_000]) {
                            let (skipped, rest) = after_skipping(&data, separator, block, skip);
                            let (_, all) = after_skipping(&data, separator, block, 0);
                            // (What is there is what reading gives: a last record that is empty and has no terminator is not one.)
                            let skipped_expected = skip.min(all.len() as u64);
                            assert_eq!(
                                skipped, skipped_expected,
                                "{count} records, block {block}, skip {skip}"
                            );
                            assert_eq!(
                                rest.as_slice(),
                                &all[skipped_expected as usize..],
                                "{count} records, last terminated {terminated}, block {block}, skip {skip}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// Skipping a few records, many times over a large input, costs what is skipped and not the size of the chunk that
    /// is being cut: a script that is for every seventh line skips six records at a time.
    #[test]
    fn skipping_a_few_records_does_not_count_the_whole_chunk_each_time() {
        let mut data = Vec::new();
        for i in 0..400_000u32 {
            data.extend_from_slice(format!("{i}\n").as_bytes());
        }
        let mut source = ChunkedSource::new(&data[..], b'\n', 1 << 20);
        let start = std::time::Instant::now();
        let mut skipped = 0;
        for _ in 0..50_000 {
            skipped += source.skip_records(6).unwrap();
            source
                .next_record()
                .unwrap()
                .expect("a record after the six");
        }
        assert_eq!(skipped, 300_000);
        assert!(
            start.elapsed() < std::time::Duration::from_millis(2500),
            "{:?} for 50,000 skips of six records",
            start.elapsed()
        );
    }
}
