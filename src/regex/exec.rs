//! The matchers.
//!
//! * `Searcher::longest` finds the leftmost-longest match of a pattern
//!   without back-references by a breadth-first simulation of the program
//!   (each thread carries the earliest start that reaches it).
//! * `Backtracker` walks the program depth-first in priority order. It finds
//!   the capture assignment of a known match (the first path, in priority
//!   order, that ends exactly at the known end), and, for patterns with
//!   back-references, also the longest end. It memoizes visited states, so
//!   it never takes exponential time.

use std::collections::HashMap;

use super::ast::{Assert, Unit};
use super::charset::{
    decode_utf8, decode_utf8_before, ext_level, is_word_byte, is_word_char, is_word_char_libc,
    simple_upper, surrogate_len,
};
use super::compile::{GroupCopy, Inst, Program};

const NONE: usize = usize::MAX;

#[cfg(test)]
thread_local! {
    /// Lets a test run the walks without taking a loop of one unit in one go, to compare.
    pub static STAR_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn star_disabled_by_test() -> bool {
    STAR_OFF.with(|c| c.get())
}

#[cfg(not(test))]
fn star_disabled_by_test() -> bool {
    false
}

#[cfg(test)]
thread_local! {
    /// Lets a test run the walks without the look at the byte before an alternative of a `Split`, to compare.
    pub static LOOK_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn look_disabled_by_test() -> bool {
    LOOK_OFF.with(|c| c.get())
}

#[cfg(not(test))]
fn look_disabled_by_test() -> bool {
    false
}

#[cfg(test)]
thread_local! {
    /// Lets a test run `inside_char` without its quick answer for a byte after an ASCII byte, to compare.
    pub static INSIDE_FAST_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn inside_fast_off_by_test() -> bool {
    INSIDE_FAST_OFF.with(|c| c.get())
}

#[cfg(not(test))]
fn inside_fast_off_by_test() -> bool {
    false
}

#[cfg(test)]
thread_local! {
    /// Lets a test run the walks without the pruning of `Backtracker::prune`, to compare.
    pub static PRUNE_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn prune_disabled_by_test() -> bool {
    PRUNE_OFF.with(|c| c.get())
}

#[cfg(not(test))]
fn prune_disabled_by_test() -> bool {
    false
}

/// A walk with back-references runs without its memo for this many steps for each unit of the text it
/// may cover and each instruction of the program, and then again with it.
const LAZY_FACTOR: u64 = 8;

/// The set of the keys of the memo: arrays of positions of one length, chosen by the program itself.
/// They are kept side by side in one vector and found by open addressing with a multiplicative hash
/// (the protection of the default hasher against chosen keys is of no use here, and a collision only
/// slows the search), so that entering a state allocates nothing.
#[derive(Default)]
struct KeySet {
    /// The length of every key (set by the first one after a `clear`).
    stride: usize,
    arena: Vec<usize>,
    /// Slots, a power of two of them: the generation in the high half and the index of the key in the
    /// low half; a slot of another generation is free, so `clear` takes no time.
    table: Vec<u64>,
    generation: u32,
    count: usize,
}

impl KeySet {
    fn hash(key: &[usize]) -> usize {
        let mut h = 0u64;
        for &w in key {
            h = (h.rotate_left(5) ^ w as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        (h ^ (h >> 29)) as usize
    }

    fn clear(&mut self) {
        self.arena.clear();
        self.count = 0;
        self.stride = 0;
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.table.fill(0);
            self.generation = 1;
        }
    }

    fn grow(&mut self) {
        let size = (self.table.len() * 2).max(1024);
        self.table.clear();
        self.table.resize(size, 0);
        let mask = size - 1;
        for index in 0..self.count {
            let key = &self.arena[index * self.stride..(index + 1) * self.stride];
            let mut i = Self::hash(key) & mask;
            while self.table[i] >> 32 == u64::from(self.generation) {
                i = (i + 1) & mask;
            }
            self.table[i] = u64::from(self.generation) << 32 | index as u64;
        }
    }

    /// Adds a key; false if it was there.
    fn insert(&mut self, key: &[usize]) -> bool {
        if self.count == 0 {
            self.stride = key.len();
            if self.generation == 0 {
                self.generation = 1;
            }
        }
        debug_assert_eq!(key.len(), self.stride);
        if (self.count + 1) * 2 > self.table.len() {
            self.grow();
        }
        let mask = self.table.len() - 1;
        let mut i = Self::hash(key) & mask;
        loop {
            let slot = self.table[i];
            if slot >> 32 != u64::from(self.generation) {
                break;
            }
            let at = (slot & 0xffff_ffff) as usize * self.stride;
            if self.arena[at..at + self.stride] == *key {
                return false;
            }
            i = (i + 1) & mask;
        }
        assert!(self.count < u32::MAX as usize, "the memo is full");
        self.table[i] = u64::from(self.generation) << 32 | self.count as u64;
        self.arena.extend_from_slice(key);
        self.count += 1;
        true
    }
}

/// Group spans of a match (group 0 is the whole match).
pub type Groups = Vec<Option<(usize, usize)>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Check {
    Fail,
    Pass,
    NeedNewline,
}
// (A unit takes up to six bytes: a sequence beyond Unicode under `--glibc-compat`.)
const RING: usize = 7;
/// Above this many (instruction, position) pairs the capture pass uses no
/// bit tables.
const BIG_TABLE_BITS: usize = 1 << 27;

#[cfg(not(test))]
fn big_table_bits() -> usize {
    BIG_TABLE_BITS
}

#[cfg(test)]
thread_local! {
    /// Lets a test lower the limit to reach the large-program path with a small input.
    pub static TEST_BIG_TABLE_BITS: std::cell::Cell<usize> = const { std::cell::Cell::new(BIG_TABLE_BITS) };
}

#[cfg(test)]
fn big_table_bits() -> usize {
    TEST_BIG_TABLE_BITS.with(|c| c.get())
}

/// Working memory of `Searcher::longest`, kept between searches so that a search allocates
/// nothing once the buffers have grown to the size of the program.
#[derive(Clone, Debug, Default)]
pub struct Scratch {
    m: usize,
    ring: Vec<Vec<(u32, usize)>>,
    slot: Vec<u32>,
    stamp: Vec<usize>,
    generation: usize,
    stack: Vec<(u32, bool)>,
    consuming: Vec<(u32, usize)>,
    /// Buffers of `Backtracker`, handed back when it is dropped.
    bt_caps: Vec<usize>,
    bt_snap: Vec<usize>,
    bt_stamp: Vec<u64>,
    bt_trail: Vec<Undo>,
    bt_stack: Vec<Choice>,
    /// The steps that the walks with back-references have done since the pattern was compiled.
    pub bt_work: u64,
    /// The next mark of the walks: it only grows, so that the marks that an earlier walk left in
    /// `bt_stamp` are old to every later one and the array is not cleared for each search.
    bt_seg: u64,
}

impl Scratch {
    fn prepare(&mut self, m: usize) {
        if self.m != m {
            self.m = m;
            self.ring = (0..RING).map(|_| Vec::new()).collect();
            self.slot = vec![u32::MAX; RING * m];
            self.stamp = vec![0; 2 * m];
            self.generation = 0;
        }
    }

    /// Leaves the buffers ready for the next search: no seed is pending.
    fn reset(&mut self) {
        // A search consumes every seed it schedules (none goes past the end of the haystack), and
        // clears the `slot` of each as it does.
        debug_assert!(self.ring.iter().all(Vec::is_empty));
        self.stack.clear();
        self.consuming.clear();
    }
}

pub struct Searcher<'a> {
    pub scratch: &'a std::cell::RefCell<Scratch>,
    pub dfa: &'a std::cell::RefCell<super::dfa::DfaSlot>,
    pub node: &'a super::ast::Node,
    /// Offsets of the groups of a fixed-width pattern (see `dfa::fixed_groups`).
    pub fixed: Option<&'a (usize, Vec<(usize, usize)>)>,
    /// Leading repetitions before a `\B` (see `star_before_not_word_boundary`); 0 for none.
    pub quirk_stars: usize,
    /// `glibc_compat`: the matcher's quirks are reproduced.
    pub glibc: bool,
    /// Off in tests that compare the DFA with the simulation.
    pub use_dfa: bool,
    pub prog: &'a Program,
    pub hay: &'a [u8],
    pub multiline: bool,
    /// The line delimiter: `^` and `$` match next to it in `M` mode.
    pub delim: u8,
    /// Address semantics (`Regex::is_match`): in `M` mode `\`` and `\'`
    /// match at line boundaries like `^` and `$`.
    pub address: bool,
    /// Text is read as characters (UTF-8 or a multibyte character set), not as bytes.
    pub utf8: bool,
    /// The characters are those of a locale of the C library (`Locale::Libc`, `Locale::Mb`).
    pub libc: bool,
    /// The characters are those of a multibyte character set other than UTF-8 (`Locale::Mb`):
    /// they are read with `mbrtowc`, and every search starts at a character boundary.
    pub mb: bool,
    /// A single-byte locale of the C library (`Locale::Sb`).
    pub sb: bool,
    pub icase: bool,
    /// `Mb`: a position known to be a character boundary (where the search starts).
    pub boundary: usize,
    /// `Mb`: the boundaries `mb_scan` has found in this line (see `BoundaryCache`).
    pub seen: &'a std::cell::RefCell<BoundaryCache>,
    /// `Mb`: a position can be inside a character (see `Regex::tails`).
    pub tails: bool,
    /// For a pattern with back-references: the pattern with each of them replaced by a copy of the
    /// group it names (see `loose_filter`). Its matches start no later and end no earlier than the
    /// original's, and it is searched in linear time, so the search with back-references starts
    /// where it matches and stops at the longest end it gives.
    pub loose: Option<&'a super::Regex>,
    /// The search may also start where `loose` matches and stop at the end it gives (else it is only
    /// asked whether anything matches).
    pub loose_full: bool,
}

/// `Mb`: positions of one line that are character boundaries, each with the valid character that
/// ends there. Later queries read forward from the nearest one instead of from the line start, so
/// a long line with no ASCII byte stays linear. Valid for one line: the caller clears it when the
/// line changes.
#[derive(Default, Debug, Clone)]
pub struct BoundaryCache {
    entries: Vec<(usize, Option<(char, usize)>)>,
}

impl BoundaryCache {
    const SIZE: usize = 16;

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    fn exact(&self, pos: usize) -> Option<Option<(char, usize)>> {
        self.entries.iter().find(|e| e.0 == pos).map(|e| e.1)
    }

    /// The nearest known boundary before `pos`.
    fn before(&self, pos: usize) -> Option<usize> {
        self.entries.iter().map(|e| e.0).filter(|&p| p < pos).max()
    }

    fn insert(&mut self, pos: usize, last: Option<(char, usize)>) {
        if self.entries.len() >= Self::SIZE {
            self.entries.remove(0);
        }
        self.entries.push((pos, last));
    }
}

impl<'a> Searcher<'a> {
    /// The character at `pos` and its length (UTF-8 or the character set of the locale).
    #[inline]
    fn dec(&self, pos: usize) -> Option<(char, usize)> {
        if self.mb {
            if self.tails
                && pos > 0
                && pos < self.hay.len()
                && !crate::locale::is_resync_byte(self.hay[pos])
            {
                // Inside a character a new one is read only from the bytes that are left of it.
                if let Some(end) = self.mb_scan_end(pos).0 {
                    return crate::locale::mb_decode(&self.hay[..end], pos);
                }
            }
            crate::locale::mb_decode(self.hay, pos)
        } else {
            decode_utf8(self.hay, pos)
        }
    }

    /// `Mb`: reads the line forward from a character boundary before `pos` (an ASCII byte that
    /// can only be a character of its own, within a bounded distance; else the start of the
    /// line, since a second byte can look like a first byte and a line cannot be read
    /// backward). Returns whether `pos` is inside a character and, if it is not, the valid
    /// character that ends at it.
    fn mb_scan(&self, pos: usize) -> (bool, Option<(char, usize)>) {
        let (inside, last) = self.mb_scan_end(pos);
        (inside.is_some(), last)
    }

    /// Like `mb_scan`, with the end of the character when `pos` is inside one.
    fn mb_scan_end(&self, pos: usize) -> (Option<usize>, Option<(char, usize)>) {
        let hay = self.hay;
        let pos = pos.min(hay.len());
        if let Some(last) = self.seen.borrow().exact(pos) {
            return (None, last);
        }
        // A position known to be a boundary before `pos`: where an earlier query ended or, for a
        // character that starts the search, nothing (the character before is not known). Reading
        // forward from it keeps a long line linear.
        let base = self
            .seen
            .borrow()
            .before(pos)
            .unwrap_or(0)
            .max(if self.boundary < pos {
                self.boundary
            } else {
                0
            });
        let mut start = pos;
        let floor = start.saturating_sub(4096);
        loop {
            if start <= base {
                start = base;
                break;
            }
            start -= 1;
            if crate::locale::is_resync_byte(hay[start]) {
                break;
            }
            if start < floor {
                start = base;
                break;
            }
        }
        let mut p = start;
        let mut last = None;
        while p < pos {
            match crate::locale::mb_decode(hay, p) {
                Some((c, l)) => {
                    if p + l > pos {
                        return (Some(p + l), None);
                    }
                    last = Some((c, l));
                    p += l;
                }
                None => {
                    last = None;
                    p += 1;
                }
            }
        }
        self.seen.borrow_mut().insert(pos, last);
        (None, last)
    }

    /// The character that ends exactly at `pos`, if there is one.
    fn dec_before(&self, pos: usize) -> Option<(char, usize)> {
        if self.mb {
            self.mb_scan(pos).1
        } else {
            decode_utf8_before(self.hay, pos)
        }
    }

    fn word_char(&self, c: char) -> bool {
        if self.libc {
            is_word_char_libc(c)
        } else {
            is_word_char(c)
        }
    }

    fn upper(&self, c: char) -> char {
        if self.libc {
            crate::locale::upper(c)
        } else {
            simple_upper(c)
        }
    }

    #[inline]
    fn unit_len(&self, u: u32, pos: usize) -> Option<usize> {
        let b = *self.hay.get(pos)?;
        match &self.prog.units[u as usize] {
            Unit::Byte(set) => set.contains(b).then_some(1),
            Unit::Any { exclude } => {
                // (An ASCII byte is a character of its own, whatever the text around it.)
                if b < 0x80 && !self.mb {
                    return exclude.is_none_or(|e| b != e && b != b'\n').then_some(1);
                }
                let Some((c, len)) = self.dec(pos) else {
                    // (At level 2 of `with_ext`: `.` takes an encoded surrogate whole.)
                    return if self.utf8 && !self.mb && exclude.is_none_or(|e| e != b) {
                        surrogate_len(self.hay, pos)
                    } else {
                        None
                    };
                };

                (exclude.is_none_or(|b| c as u32 != b as u32 && c != '\n')).then_some(len)
            }
            Unit::Chars(cs) => {
                // (An ASCII byte is a character of its own, and the set was asked about it beforehand.)
                if b < 0x80 && !self.mb && !self.sb {
                    if let Some(t) = &self.prog.ascii[u as usize] {
                        return (t[(b >> 6) as usize] >> (b & 63) & 1 == 1).then_some(1);
                    }
                }
                // An invalid byte matches no set (`--glibc-compat`: but a negated set under `I`
                // takes some pairs of bytes that the library reads as one character).
                let Some((c, len)) = self.dec(pos) else {
                    let n = if self.glibc && self.mb && cs.negated && cs.icase && cs.lib.is_some() {
                        crate::locale::icase_seq(&self.hay[pos..])
                    } else {
                        0
                    };
                    return (n > 0).then_some(n);
                };
                // `--glibc-compat`: the matcher of the library takes the first byte(s) of some
                // characters as a character of its own (the match then ends inside the character).
                if self.glibc && self.mb && len >= 2 {
                    if let Some(lib) = &cs.lib {
                        let n = lib.0.partial_len(&self.hay[pos..pos + len]);
                        if n > 0 {
                            return Some(n);
                        }
                    }
                }
                // (A sequence beyond Unicode belongs to no class: a negated set of the library takes it,
                // whatever the library says of the stand-in character.)
                let hit = if c == super::charset::BEYOND_UNICODE
                    && self.hay[pos] >= 0xf4
                    && cs.lib.is_some()
                {
                    cs.negated && cs.exclude.is_none_or(|b| b != self.hay[pos])
                } else if self.mb {
                    cs.matches_seq(c, &self.hay[pos..pos + len])
                } else {
                    cs.matches_char(c)
                };
                if hit {
                    return Some(len);
                }
                None
            }
        }
    }

    pub fn word_after(&self, pos: usize) -> bool {
        if pos >= self.hay.len() {
            return false;
        }
        if self.utf8 {
            // An invalid byte counts as the character of the same number (glibc reads it
            // that way), though `\w` does not match it.
            match self.dec(pos) {
                Some((c, _)) => self.word_char(c),
                None => self.word_char(self.hay[pos] as char),
            }
        } else {
            is_word_byte(self.hay[pos])
        }
    }

    pub fn word_before(&self, pos: usize) -> bool {
        if pos == 0 {
            return false;
        }
        if self.utf8 {
            match self.dec_before(pos) {
                Some((c, _)) => self.word_char(c),
                None => self.word_char(self.hay[pos - 1] as char),
            }
        } else {
            is_word_byte(self.hay[pos - 1])
        }
    }

    /// Checks an assertion at `pos` for a match that started at `start`.
    ///
    /// Outside `M` mode GNU sed still lets `^` match after a newline that the
    /// match itself consumed, and `$` before a newline that the match goes
    /// on to consume (`a\n^b` and `a$\nb` match "a\nb"). `^` and `$` at the
    /// edges of a match only match at the buffer edges. `Pass` means the
    /// assertion holds; `NeedNewline` that it holds only if the next step
    /// consumes the newline at `pos`.
    fn assert_check(&self, a: Assert, pos: usize, start: usize) -> Check {
        let len = self.hay.len();
        let hold = |b: bool| if b { Check::Pass } else { Check::Fail };
        match a {
            Assert::LineStart => hold(
                pos == 0
                    || (self.multiline && self.hay[pos - 1] == self.delim)
                    || (self.delim == b'\n' && self.hay[pos - 1] == b'\n' && pos > start),
            ),
            Assert::LineEnd => {
                if pos == len || (self.multiline && self.hay[pos] == self.delim) {
                    Check::Pass
                } else if self.delim == b'\n' && self.hay[pos] == b'\n' {
                    Check::NeedNewline
                } else {
                    Check::Fail
                }
            }
            Assert::BufStart if self.address && self.multiline => {
                self.assert_check(Assert::LineStart, pos, start)
            }
            Assert::BufEnd if self.address && self.multiline => {
                self.assert_check(Assert::LineEnd, pos, start)
            }
            Assert::BufStart | Assert::BufEnd => hold(self.assert_ok(a, pos)),
            // Word assertions never hold inside a multibyte character.
            _ => hold(!self.inside_char(pos) && self.assert_ok(a, pos)),
        }
    }

    fn assert_ok(&self, a: Assert, pos: usize) -> bool {
        let len = self.hay.len();
        match a {
            Assert::LineStart | Assert::LineEnd => {
                unreachable!("`assert_check` decides `^` and `$`")
            }
            Assert::BufStart => pos == 0,
            Assert::BufEnd => pos == len,
            Assert::WordBoundary => self.word_before(pos) != self.word_after(pos),
            Assert::NotWordBoundary => self.word_before(pos) == self.word_after(pos),
            Assert::WordStart => !self.word_before(pos) && self.word_after(pos),
            Assert::WordEnd => self.word_before(pos) && !self.word_after(pos),
            Assert::NoWordBefore => !self.word_before(pos),
            Assert::NoWordAfter => !self.word_after(pos),
        }
    }

    /// Distance to the next candidate start. GNU sed tries every byte
    /// offset, also inside a multibyte character in UTF-8 (`s/\xa9/x/`
    /// matches the second byte of `é`, `s/x*/-/g` splits it); units that
    /// need a whole character simply fail there. Some patterns only start
    /// at character boundaries (`Program::char_starts`).
    fn step_len(&self, pos: usize) -> usize {
        if self.prog.char_starts {
            self.dec(pos).map_or(1, |(_, l)| l)
        } else {
            1
        }
    }

    /// In UTF-8, whether `pos` falls inside a valid multibyte character.
    fn inside_char(&self, pos: usize) -> bool {
        if !self.utf8 || pos == 0 || pos >= self.hay.len() {
            return false;
        }
        if self.mb {
            return self.mb_scan(pos).0;
        }
        // A character that holds `pos` and began before it has a byte before `pos` that is not ASCII
        // (a lead or a continuation byte), whether the text is valid or not.
        if self.hay[pos - 1] < 0x80 && !inside_fast_off_by_test() {
            return false;
        }
        (1..=if ext_level() > 0 { 5 } else { 3 }).any(|back| {
            pos >= back && decode_utf8(self.hay, pos - back).is_some_and(|(_, l)| l > back)
        })
    }

    fn may_start(&self, pos: usize) -> bool {
        // (`Mb`: a search starts at a boundary and steps by characters, so it never asks.)
        if self.prog.char_starts && !self.mb && self.inside_char(pos) {
            return false;
        }
        match &self.prog.first_bytes {
            None => true,
            Some(set) => pos < self.hay.len() && set.contains(self.hay[pos]),
        }
    }

    /// Whether there is a match anywhere (address semantics, see `address`):
    /// only the overall match matters, so the capture pass, with its
    /// stricter reading of `$`, is skipped unless back-references need it.
    pub fn exists(&self) -> bool {
        if self.prog.has_backrefs {
            return self.search(0).is_some();
        }
        // (With `with_ext` the DFAs do not know a sequence beyond Unicode, see `dfa_span`.)
        if self.use_dfa && !(ext_level() > 0 && self.hay.iter().any(|&b| b >= 0xed)) {
            let mut slot = self.dfa.borrow_mut();
            if let Some(set) = slot.get(self.prog, self.node, self.utf8, self.mb, self.delim) {
                if let Ok(found) = set.unanchored.is_match(self.hay) {
                    return found;
                }
            }
        }
        self.longest(0).is_some()
    }

    /// The leftmost-longest match span from `from` by the DFAs; `None` if they do not apply
    /// (the haystack has bytes they do not handle, or the program is out of their reach), and
    /// `Some(None)` for "no match".
    fn dfa_span(&self, from: usize) -> Option<Option<(usize, usize)>> {
        if !self.use_dfa {
            return None;
        }
        // (With `with_ext` a sequence beyond Unicode is one character, which the DFAs do not know.)
        if ext_level() > 0 && self.hay.iter().any(|&b| b >= 0xed) {
            return None;
        }
        let mut slot = self.dfa.borrow_mut();
        let set = slot.get(self.prog, self.node, self.utf8, self.mb, self.delim)?;
        // The earliest end of any match, then the leftmost start of a match ending there. A match
        // that starts earlier must end later: try those starts one by one (within a budget).
        let hay = self.hay;
        let Ok(first) = set.unanchored.first_end(hay, from) else {
            return None;
        };
        let Some(e1) = first else { return Some(None) };
        let Ok(Some(s1)) = set.reverse.leftmost_start(hay, from, e1) else {
            return None;
        };
        let mut budget = 256 + 4 * (e1 - from);
        for s in from..s1 {
            if self
                .prog
                .first_bytes
                .as_ref()
                .is_some_and(|fb| !fb.contains(hay[s]))
            {
                continue;
            }
            match set.forward.longest_from(hay, s, &mut budget) {
                Ok(Some(e)) => return Some(Some((s, e))),
                Ok(None) => {}
                Err(_) => return None,
            }
        }
        let mut unlimited = usize::MAX;
        match set.forward.longest_from(hay, s1, &mut unlimited) {
            Ok(Some(e)) => Some(Some((s1, e))),
            _ => None,
        }
    }

    /// The empty match glibc reports instead of one at `s` when a leading repetition could consume
    /// a character there: it is put after that character (see `star_before_not_word_boundary`).
    fn end_of_star_run(&self, s: usize) -> (usize, usize) {
        let l = self
            .unit_len(0, s)
            .filter(|&l| l > 0)
            .expect("the caller saw a character here");
        (s + l, s + l)
    }

    /// The leftmost-longest match span from `from`, for a pattern with no back-references.
    pub fn loose_span(&self, from: usize) -> Option<(usize, usize)> {
        match self.dfa_span(from) {
            Some(span) => span,
            None => self.longest(from),
        }
    }

    /// Finds the leftmost-longest match starting at or after `start`.
    pub fn search(&self, start: usize) -> Option<(usize, Groups)> {
        let len = self.hay.len();
        let mut from = start;
        // A match that ended inside a character (a lone lead byte of the pattern, or
        // `--glibc-compat`) leaves the search there: it goes on at the next character.
        if self.mb && start > 0 && start < len {
            if let Some(end) = self.mb_scan_end(start).0 {
                from = end;
            }
        }
        loop {
            debug_assert!(
                from <= len,
                "a search starts inside the haystack and steps by whole characters"
            );
            let (s, e) = if self.prog.has_backrefs {
                let mut bt = Backtracker::new(self, false);
                let mut s = from;
                loop {
                    bt.ceiling = None;
                    if self.may_start(s) {
                        if let Some(e) = bt.run(s, None) {
                            // With an assertion in the pattern glibc loses the whole search when
                            // a path through an unset group that can be empty also reaches the end
                            // (`(\<()|())\2` on `b`).
                            if s == start
                                && e == s
                                && bt.hit_unset
                                && self.prog.insts.iter().any(|i| matches!(i, Inst::Assert(_)))
                            {
                                return None;
                            }
                            break (s, e);
                        }
                        // glibc gives up the whole search when its attempt at the first position
                        // fails because it refuses an empty group there (`(a?){2}\1` on `baaa`).
                        if s == start && bt.hit {
                            return None;
                        }
                        // The walk was costly and the loosened pattern said where a match can
                        // start next, or that none can (see `Backtracker::run`).
                        if bt.none_after {
                            return None;
                        }
                        if let Some(next) = bt.skip_to.take() {
                            s = next;
                            continue;
                        }
                    }
                    if s >= len {
                        return None;
                    }
                    s += self.step_len(s);
                }
            } else {
                match self.dfa_span(from) {
                    Some(span) => span?,
                    None => self.longest(from)?,
                }
            };
            let shifted = self.quirk_stars > 0
                && s == e
                && s > 0
                && self.unit_len(0, s).is_some_and(|l| l > 0);
            let (s, e) = if shifted {
                self.end_of_star_run(s)
            } else {
                (s, e)
            };
            let mut groups = vec![None; self.prog.ngroups + 1];
            groups[0] = Some((s, e));
            if shifted {
                // The groups, if any, took no part in the match glibc reports.
                return Some((s, groups));
            }
            if self.prog.ngroups == 0 {
                return Some((s, groups));
            }
            if let Some((width, offsets)) = self.fixed {
                // Every unit of such a pattern takes exactly one byte.
                debug_assert_eq!(e - s, *width);
                for (slot, &(a, b)) in groups.iter_mut().zip(offsets).skip(1) {
                    *slot = Some((s + a, s + b));
                }
                return Some((s, groups));
            }
            // GNU sed assigns the subexpressions with the strict reading of
            // `$` (see `assert_check`); when no such path reaches the end,
            // it gives up this start and searches on.
            let mut bt = Backtracker::new(self, true);
            // The registers of a group like `(a*)*` come from the first path that reaches `e`
            // without an empty iteration after a non-empty one, if there is one; the empty
            // iteration only makes the back-reference match (`(a*)*\1b` on `ab`).
            bt.no_empty = self.prog.has_backrefs && self.glibc;
            let found = bt.run(s, Some(e)).is_some() || {
                bt.no_empty = false;
                bt.run(s, Some(e)).is_some()
            };
            if found {
                for (g, slot) in groups.iter_mut().enumerate().skip(1) {
                    let (a, b) = (bt.caps[2 * g], bt.caps[2 * g + 1]);
                    if a != NONE && b != NONE {
                        *slot = Some((a, b));
                    }
                }
                return Some((s, groups));
            }
            if s >= len {
                return None;
            }
            from = s + self.step_len(s);
        }
    }

    /// Breadth-first simulation for patterns without back-references.
    fn longest(&self, start: usize) -> Option<(usize, usize)> {
        let prog = self.prog;
        let m = prog.insts.len();
        let len = self.hay.len();
        let mut scratch = self.scratch.borrow_mut();
        scratch.prepare(m);
        scratch.reset();
        let Scratch {
            ring,
            slot,
            stamp,
            generation,
            stack,
            consuming,
            ..
        } = &mut *scratch;
        let mut pending = 0usize;
        let mut best: Option<(usize, usize)> = None;
        // Closure entries carry whether the path must consume a newline next (in `stack`).
        let mut next_cand = start;
        let mut p = start;
        loop {
            let r = p % RING;
            let mut seeds = std::mem::take(&mut ring[r]);
            for &(pc, _) in &seeds {
                slot[r * m + pc as usize] = u32::MAX;
            }
            pending -= seeds.len();
            if seeds.len() > 1 {
                seeds.sort_by_key(|&(_, st)| st);
            }
            let is_cand = p == next_cand;
            if is_cand && p < len {
                next_cand = p + self.step_len(p);
            }
            if best.is_none() && is_cand && self.may_start(p) {
                seeds.push((0, p));
            }
            if seeds.is_empty() {
                if p >= len || (best.is_some() && pending == 0) {
                    ring[r] = seeds;
                    break;
                }
                ring[r] = seeds;
                p += 1;
                continue;
            }
            *generation += 1;
            let generation = *generation;
            consuming.clear();
            for &(pc0, st) in &seeds {
                if let Some((bs, _)) = best {
                    if st > bs {
                        continue;
                    }
                }
                stack.push((pc0, false));
                while let Some((pc, nl)) = stack.pop() {
                    let pcu = pc as usize;
                    let si = pcu + if nl { m } else { 0 };
                    if stamp[si] == generation {
                        continue;
                    }
                    stamp[si] = generation;
                    match prog.insts[pcu] {
                        Inst::Unit(_) => consuming.push((pc, st)),
                        Inst::Split(a, b) => {
                            stack.push((b, nl));
                            stack.push((a, nl));
                        }
                        Inst::Jmp(a) => stack.push((a, nl)),
                        Inst::Open(_) | Inst::Close(..) => stack.push((pc + 1, nl)),
                        Inst::Assert(a) => match self.assert_check(a, p, st) {
                            Check::Pass => stack.push((pc + 1, nl)),
                            Check::NeedNewline => stack.push((pc + 1, true)),
                            Check::Fail => {}
                        },
                        Inst::Backref(_) => {
                            unreachable!("the simulation runs only without back-references")
                        }
                        Inst::Match if nl => {}
                        Inst::Match => match best {
                            None => best = Some((st, p)),
                            Some((bs, be)) => {
                                if st < bs || (st == bs && p > be) {
                                    best = Some((st, p));
                                }
                            }
                        },
                    }
                }
            }
            seeds.clear();
            ring[r] = seeds;
            if p < len {
                for &(pc, st) in consuming.iter() {
                    // A seed that started after the best match was dropped above.
                    debug_assert!(best.is_none_or(|(bs, _)| st <= bs));
                    let Inst::Unit(u) = prog.insts[pc as usize] else {
                        unreachable!()
                    };
                    if let Some(l) = self.unit_len(u, p) {
                        let q = (p + l) % RING;
                        let npc = pc + 1;
                        let k = q * m + npc as usize;
                        if slot[k] == u32::MAX {
                            slot[k] = ring[q].len() as u32;
                            ring[q].push((npc, st));
                            pending += 1;
                        } else {
                            // The seeds are taken in order of their start, so the thread that is
                            // already there started no later.
                            debug_assert!(ring[q][slot[k] as usize].1 <= st);
                        }
                    }
                }
            }
            if p >= len {
                break;
            }
            p += 1;
        }
        best
    }
}

/// Depth-first matcher in priority order, with capture registers.
///
/// Capture rules (observed from GNU sed): an `Open` records the start and
/// clears the end. A `Close` that ends a non-empty match records the end and
/// takes a snapshot of all registers. A `Close` that ends an empty match of a
/// group that is the whole body of an optional repetition, when that group
/// already has a value in the snapshot, restores all registers from the
/// snapshot (so an empty last iteration does not erase the previous one);
/// otherwise it records the empty match. When it restores, and the group is the body of the
/// loop of `*`, `+` or `{m,}` and is not itself a repetition, a back-reference sees the group
/// as empty at that position (`empty_slot`) although the registers hold the earlier value.
///
/// Loops: between two consumed characters a path may come back to a `Split`
/// whose preferred alternative it already went through; it then takes the
/// other alternative (so an empty iteration ends the loop instead of
/// killing the path), and a `Split` whose two alternatives were both taken
/// ends the path.
///
/// Without back-references a table of viable states (those from which the
/// known match end is reachable) is computed first, backwards, so the walk
/// never strays; with back-references the walk backtracks, memoizing the
/// states reached right after consuming input together with the registers
/// that back-references can read.
struct Backtracker<'s, 'a> {
    s: &'s Searcher<'a>,
    caps: Vec<usize>,
    snap: Vec<usize>,
    trail: Vec<Undo>,
    stack: Vec<Choice>,
    stamp: Vec<u64>,
    seg: u64,
    next_seg: u64,
    viable: Vec<u64>,
    free_a: Vec<u64>,
    free_b: Vec<u64>,
    /// Keep to paths with no assertion after the last character.
    halt_free: bool,
    base: usize,
    memo_bits: Vec<u64>,
    memo_set: KeySet,
    /// The key being built (kept to avoid allocating one for every state).
    key_buf: Vec<usize>,
    keyed: &'s [usize],
    /// `$` only matches at a real line end (no newline consumed later).
    strict: bool,
    /// The match is too long for the bit tables (see `run`).
    big: bool,
    /// For the current start: the instructions reached at each position by a walk of the program
    /// that ignores back-references (see `copy_ok`), once needed.
    reach: Option<Vec<u64>>,
    /// The positions at which a copy of a group, entered at a position, can close (see `copy_ok`),
    /// by the closing instruction and the entry position.
    body_closes: HashMap<(u32, usize), Vec<usize>>,
    /// Paths that end an iteration of a group whose body is a repetition empty after a non-empty
    /// one are not taken (see `Searcher::search`).
    no_empty: bool,
    /// The last back-reference `copy_ok` refused was one to an empty group at the start of the
    /// match.
    refused: bool,
    /// Some path that `copy_ok` refused for that reason would have matched (see `Searcher::search`).
    hit: bool,
    /// Some path that went through a back-reference to an unset group that can be empty, at the
    /// start of the match, reached the end of the pattern.
    hit_unset: bool,
    /// The path being followed is of that kind.
    unset_path: bool,
    /// The longest end any match from the current start can have (see `Searcher::loose`): a path
    /// that reaches it ends the walk. `None` for no bound.
    ceiling: Option<usize>,
    /// Instructions executed by the walks of this value (the budget of `lazy` counts them).
    steps: u64,
    /// The walk does not memoize yet: it runs free until it has done `budget` steps, and then again
    /// with the memo (a path that is found twice is walked twice, which a memo only prevents, so the
    /// result is the same; and most walks end well within the budget, with no memo to build).
    lazy: bool,
    budget: u64,
    /// The walk stopped because it used its budget.
    over: bool,
    /// A loop of one unit is taken in one go (see `Program::star_unit`); under the same conditions as `look`.
    star: bool,
    /// Alternatives that cannot begin with the byte at hand are not followed (see `Program::lookahead`); not
    /// in a locale where the bytes of a character are not those of UTF-8 or ASCII.
    look: bool,
    /// Paths that cannot hold the back-reference after the group they are in are dropped (see
    /// `Program::prune_groups`); not under `I`, where the back-reference may take other bytes, nor with the
    /// glibc quirks, whose walk goes on past a refused back-reference.
    prune: bool,
    /// `steps` when the current walk began.
    run_steps0: u64,
    /// The loosened pattern (see `Searcher::loose`) found no match from the start of the walk on.
    none_after: bool,
    /// It found that no match starts before this position.
    skip_to: Option<usize>,
    /// What it found last: from where it looked, and the leftmost start and the longest end there.
    known: Option<(usize, usize, usize)>,
}

/// `copy_ok` looks at matches that are not longer than this many bytes, and at groups with at
/// most this many copies.
const COPY_SPAN_LIMIT: usize = 256;
const MAX_COPIES: usize = 16;

#[derive(Clone, Copy, Debug)]
enum Undo {
    Cap(u32, usize),
    Snap(u32, usize),
    Stamp(u32, u64),
}

#[derive(Clone, Copy, Debug)]
struct Choice {
    pc: u32,
    pos: usize,
    trail: usize,
    seg: u64,
    /// The path must consume the newline at `pos` next (see `assert_check`).
    nl: bool,
    /// An assertion was checked since the last consumed character.
    c: bool,
}

impl Drop for Backtracker<'_, '_> {
    fn drop(&mut self) {
        if let Ok(mut sc) = self.s.scratch.try_borrow_mut() {
            sc.bt_caps = std::mem::take(&mut self.caps);
            sc.bt_snap = std::mem::take(&mut self.snap);
            sc.bt_stamp = std::mem::take(&mut self.stamp);
            sc.bt_trail = std::mem::take(&mut self.trail);
            sc.bt_stack = std::mem::take(&mut self.stack);
            sc.bt_work += self.steps;
            sc.bt_seg = self.next_seg;
        }
    }
}

impl<'s, 'a> Backtracker<'s, 'a> {
    fn new(s: &'s Searcher<'a>, strict: bool) -> Self {
        // Two registers per group, then four more per group: whether it was last closed in a
        // middle copy of a bounded repetition (`Inst::Close`), which instruction closed it, and
        // where and by which instruction an empty iteration closed it (`empty_slot`); and a last
        // register for the shadow mark (see the `Backref` case of `run`).
        let n = if s.prog.quirks {
            6 * (s.prog.ngroups + 1) + 1
        } else {
            4 * (s.prog.ngroups + 1)
        };
        let keyed = &s.prog.keyed[..];
        let (mut caps, mut snap, mut stamp, mut trail, mut stack, seg) = {
            let mut sc = s.scratch.borrow_mut();
            let seg = sc.bt_seg.max(1);
            (
                std::mem::take(&mut sc.bt_caps),
                std::mem::take(&mut sc.bt_snap),
                std::mem::take(&mut sc.bt_stamp),
                std::mem::take(&mut sc.bt_trail),
                std::mem::take(&mut sc.bt_stack),
                seg,
            )
        };
        caps.clear();
        caps.resize(n, NONE);
        snap.clear();
        snap.resize(n, NONE);
        // (Zeros only for a program that has none yet: older marks are below `seg`.)
        stamp.resize(s.prog.insts.len(), 0);
        trail.clear();
        stack.clear();
        Backtracker {
            s,
            caps,
            snap,
            trail,
            stack,
            stamp,
            seg,
            next_seg: seg + 1,
            viable: Vec::new(),
            free_a: Vec::new(),
            free_b: Vec::new(),
            halt_free: false,
            base: 0,
            memo_bits: Vec::new(),
            memo_set: KeySet::default(),
            key_buf: Vec::new(),
            keyed,
            strict,
            big: false,
            reach: None,
            body_closes: HashMap::new(),
            hit: false,
            hit_unset: false,
            ceiling: None,
            steps: 0,
            lazy: false,
            budget: 0,
            over: false,
            look: !s.mb && !s.sb && !look_disabled_by_test(),
            star: s.prog.has_backrefs && !s.mb && !s.sb && !star_disabled_by_test(),
            prune: !s.icase
                && !s.glibc
                && !s.prog.quirks
                && !s.prog.prune_groups.is_empty()
                && !prune_disabled_by_test(),
            run_steps0: 0,
            none_after: false,
            skip_to: None,
            known: None,
            unset_path: false,
            no_empty: false,
            refused: false,
        }
    }

    #[inline]
    fn set_cap(&mut self, i: usize, v: usize) {
        if self.caps[i] != v {
            self.trail.push(Undo::Cap(i as u32, self.caps[i]));
            self.caps[i] = v;
        }
    }

    #[inline]
    fn set_snap(&mut self, i: usize, v: usize) {
        if self.snap[i] != v {
            self.trail.push(Undo::Snap(i as u32, self.snap[i]));
            self.snap[i] = v;
        }
    }

    #[inline]
    fn mark(&mut self, pc: u32) {
        let old = self.stamp[pc as usize];
        if old != self.seg {
            self.trail.push(Undo::Stamp(pc, old));
            self.stamp[pc as usize] = self.seg;
        }
    }

    #[inline]
    fn seen(&self, pc: u32) -> bool {
        self.stamp[pc as usize] == self.seg
    }

    fn undo(&mut self, to: usize) {
        while self.trail.len() > to {
            match self.trail.pop().unwrap() {
                Undo::Cap(i, v) => self.caps[i as usize] = v,
                Undo::Snap(i, v) => self.snap[i as usize] = v,
                Undo::Stamp(pc, v) => self.stamp[pc as usize] = v,
            }
        }
    }

    fn new_segment(&mut self) {
        self.seg = self.next_seg;
        self.next_seg += 1;
    }

    #[inline]
    fn bit(t: &[u64], k: usize) -> bool {
        t[k / 64] & (1 << (k % 64)) != 0
    }

    #[inline]
    fn set_bit(t: &mut [u64], k: usize) {
        t[k / 64] |= 1 << (k % 64);
    }

    /// Whether the walk may be in this state. `c` tells that an assertion
    /// was checked since the last consumed character.
    #[inline]
    fn is_viable(&self, pc: u32, pos: usize, c: bool) -> bool {
        if self.viable.is_empty() {
            return true;
        }
        let m = self.s.prog.insts.len();
        let k = (pos - self.base) * m + pc as usize;
        if !self.halt_free {
            return Self::bit(&self.viable, k);
        }
        Self::bit(&self.free_a, k) || (!c && Self::bit(&self.free_b, k))
    }

    /// Backward reachability of `(Match, end)` for patterns without
    /// back-references.
    ///
    /// GNU sed prefers a path that reaches the end without checking an
    /// assertion after its last character: `(ab|a)(\b|b)` on `ab` gives `a`
    /// and `b`. So besides the plain table (`viable`) two more are computed:
    /// `free_a`, states that reach the end through at least one more
    /// character with no assertion after the last one, and `free_b`, states
    /// at the end that reach `Match` without any assertion. When such a path
    /// exists from the start, the walk keeps to them.
    fn compute_viable(&mut self, start: usize, end: usize) {
        let prog = self.s.prog;
        let m = prog.insts.len();
        let rows = end - start + 1;
        let words = (rows * m).div_ceil(64);
        for t in [&mut self.viable, &mut self.free_a, &mut self.free_b] {
            t.clear();
            t.resize(words, 0);
        }
        self.base = start;
        let preds = &prog.preds;
        let mut work: Vec<u32> = Vec::new();
        let strict = self.strict;
        let s = self.s;
        let assert_passes = |a: Assert, pos: usize| match s.assert_check(a, pos, start) {
            Check::Pass => true,
            Check::NeedNewline => pos != end && !strict,
            Check::Fail => false,
        };
        for pos in (start..=end).rev() {
            let row = (pos - start) * m;
            // free_b: pure epsilon paths to Match without assertions.
            if pos == end {
                work.clear();
                for (pc, inst) in prog.insts.iter().enumerate().take(m) {
                    if matches!(inst, Inst::Match) {
                        Self::set_bit(&mut self.free_b, row + pc);
                        work.push(pc as u32);
                    }
                }
                while let Some(q) = work.pop() {
                    for &p in &preds[q as usize] {
                        let k = row + p as usize;
                        if Self::bit(&self.free_b, k)
                            || matches!(prog.insts[p as usize], Inst::Assert(_))
                        {
                            continue;
                        }
                        Self::set_bit(&mut self.free_b, k);
                        work.push(p);
                    }
                }
            }
            for (table, free) in [(0, false), (1, true)] {
                work.clear();
                for (pc, inst) in prog.insts.iter().enumerate().take(m) {
                    let ok = match *inst {
                        Inst::Match => !free && pos == end,
                        Inst::Unit(u) => match s.unit_len(u, pos) {
                            Some(l) if pos + l <= end => {
                                let k = (pos + l - start) * m + pc + 1;
                                if free {
                                    Self::bit(&self.free_a, k) || Self::bit(&self.free_b, k)
                                } else {
                                    Self::bit(&self.viable, k)
                                }
                            }
                            _ => false,
                        },
                        _ => false,
                    };
                    if ok {
                        let t = if table == 0 {
                            &mut self.viable
                        } else {
                            &mut self.free_a
                        };
                        Self::set_bit(t, row + pc);
                        work.push(pc as u32);
                    }
                }
                while let Some(q) = work.pop() {
                    for &p in &preds[q as usize] {
                        let k = row + p as usize;
                        let t = if table == 0 {
                            &self.viable
                        } else {
                            &self.free_a
                        };
                        if Self::bit(t, k) {
                            continue;
                        }
                        if let Inst::Assert(a) = prog.insts[p as usize] {
                            if !assert_passes(a, pos) {
                                continue;
                            }
                        }
                        let t = if table == 0 {
                            &mut self.viable
                        } else {
                            &mut self.free_a
                        };
                        Self::set_bit(t, k);
                        work.push(p);
                    }
                }
            }
        }
        self.halt_free = Self::bit(&self.free_a, 0) || Self::bit(&self.free_b, 0);
    }

    /// Marks a state reached right after consuming input; false if it was
    /// reached before.
    #[inline(always)]
    fn memo(&mut self, pc: u32, pos: usize) -> bool {
        if self.lazy {
            return true;
        }
        self.memo_new(pc, pos)
    }

    fn memo_new(&mut self, pc: u32, pos: usize) -> bool {
        if self.big {
            return self.memo_set.insert(&[pc as usize, pos]);
        }
        if self.s.prog.has_backrefs {
            let mut key = std::mem::take(&mut self.key_buf);
            key.clear();
            key.push(pc as usize);
            key.push(pos);
            for &g in self.keyed {
                key.extend_from_slice(&self.caps[2 * g..2 * g + 2]);
                key.extend_from_slice(&self.snap[2 * g..2 * g + 2]);
                key.push(self.caps[self.mid_slot(g)]);
                key.push(self.snap[self.mid_slot(g)]);
                key.push(self.caps[self.closer_slot(g)]);
                key.push(self.snap[self.closer_slot(g)]);
                if self.s.prog.quirks {
                    key.push(self.caps[self.empty_slot(g)]);
                    key.push(self.caps[self.empty_closer_slot(g)]);
                }
            }
            if self.s.prog.quirks {
                key.push(self.caps[6 * (self.s.prog.ngroups + 1)]);
            }
            let mut bitsv = 0usize;
            for g in 1..=self.s.prog.ngroups.min(63) {
                if self.snap[2 * g] != NONE {
                    bitsv |= 1 << g;
                }
            }
            key.push(bitsv);
            let new = self.memo_set.insert(&key);
            self.key_buf = key;
            return new;
        }
        let m = self.s.prog.insts.len();
        let k = (pos - self.base) * m + pc as usize;
        if self.memo_bits[k / 64] & (1 << (k % 64)) != 0 {
            return false;
        }
        self.memo_bits[k / 64] |= 1 << (k % 64);
        true
    }

    /// The register of group `g` that tells whether it was last closed in a middle copy of a
    /// bounded repetition.
    #[inline]
    fn mid_slot(&self, g: usize) -> usize {
        2 * (self.s.prog.ngroups + 1) + g
    }

    /// Whether the value of group `g` may be used by a back-reference.
    ///
    /// GNU sed does not find every match that back-references allow when the group is repeated
    /// and its copies are told apart only by position: if another copy of the group could also
    /// end where the group did, the value is not usable when that copy is an earlier one that
    /// starts no later, or a later one that starts later. Exceptions: for a group whose body
    /// cannot be empty, an optional copy is not hindered by a mandatory one that starts where it
    /// does; for one whose body can be empty, a mandatory copy is not hindered by an optional one.
    /// The copies are those of the program (a repetition `{m,n}` is expanded to `m` mandatory and
    /// `n - m` optional copies; `+` and `*` end in one looping copy). Where a copy could start is
    /// found by walking the program from the start of the match, ignoring back-references.
    /// An empty last iteration of a loop that gave its earlier value back counts as a copy that
    /// ends where it is (see `empty_slot`).
    fn copy_ok(&mut self, g: usize, start: usize, pos: usize) -> bool {
        let prog = self.s.prog;
        let copies = &prog.copies[g];
        if copies.is_empty() || copies.len() > MAX_COPIES {
            return true;
        }
        let (mut s, mut e, mut closer) = (
            self.caps[2 * g],
            self.caps[2 * g + 1],
            self.caps[self.closer_slot(g)],
        );
        let ep = if prog.quirks {
            self.caps[self.empty_slot(g)]
        } else {
            NONE
        };
        if ep != NONE {
            (s, e, closer) = (ep, ep, self.caps[self.empty_closer_slot(g)]);
        }
        if s == NONE || e == NONE || closer == NONE || e > start + COPY_SPAN_LIMIT {
            return true;
        }
        let words = prog.insts.len().div_ceil(64);
        if self.reach.is_none() {
            let limit = (start + COPY_SPAN_LIMIT).min(self.s.hay.len());
            self.reach = Some(self.simulate(start, start, limit, 0, None, words));
        }
        let closer = closer as u32;
        let mandatory = |q: u32| {
            copies
                .iter()
                .find(|c| c.close == q)
                .is_none_or(|c| c.mandatory)
        };
        let nullable = copies[0].nullable;
        for c in copies {
            if c.close == closer {
                continue;
            }
            for open_pos in start..=e {
                let row = (open_pos - start) * words;
                let reach = self.reach.as_ref().unwrap();
                if reach[row + c.open as usize / 64] & (1 << (c.open % 64)) == 0 {
                    continue;
                }
                if !self.closes_at(c, open_pos, e) {
                    continue;
                }
                let conflict = if c.close < closer {
                    open_pos < s
                        || (open_pos == s
                            && !(!nullable && mandatory(c.close) && !mandatory(closer)))
                } else {
                    open_pos > s && !(nullable && mandatory(closer) && !mandatory(c.close))
                };
                if conflict {
                    self.refused = s == e && s == start && pos == start;
                    return false;
                }
            }
        }
        true
    }

    /// Whether the copy `c` of a group, entered at `open_pos`, can close at `e`.
    fn closes_at(&mut self, c: &GroupCopy, open_pos: usize, e: usize) -> bool {
        if !self.body_closes.contains_key(&(c.close, open_pos)) {
            let words = self.s.prog.insts.len().div_ceil(64);
            let limit = (open_pos + COPY_SPAN_LIMIT).min(self.s.hay.len());
            let table = self.simulate(open_pos, open_pos, limit, c.open, Some(c.close), words);
            let closes: Vec<usize> = (0..=limit - open_pos)
                .filter(|&p| table[p * words + c.close as usize / 64] & (1 << (c.close % 64)) != 0)
                .map(|p| open_pos + p)
                .collect();
            self.body_closes.insert((c.close, open_pos), closes);
        }
        self.body_closes[&(c.close, open_pos)]
            .binary_search(&e)
            .is_ok()
    }

    /// Which instructions can be reached from `entry` at `from`, at each position up to `limit`
    /// (row `p - from`, one bit per instruction). Back-references and `Match` lead nowhere, and
    /// a path does not go past `stop`.
    fn simulate(
        &self,
        start: usize,
        from: usize,
        limit: usize,
        entry: u32,
        stop: Option<u32>,
        words: usize,
    ) -> Vec<u64> {
        let s = self.s;
        let prog = s.prog;
        let rows = limit - from + 1;
        let mut table = vec![0u64; rows * words];
        let mut seeds: Vec<Vec<u32>> = vec![Vec::new(); rows];
        seeds[0].push(entry);
        let mut stack: Vec<u32> = Vec::new();
        for p in 0..rows {
            stack.clear();
            stack.append(&mut seeds[p]);
            let row = p * words;
            while let Some(pc) = stack.pop() {
                let (w, b) = (row + pc as usize / 64, 1u64 << (pc % 64));
                if table[w] & b != 0 {
                    continue;
                }
                table[w] |= b;
                match prog.insts[pc as usize] {
                    Inst::Split(a, b) => {
                        stack.push(b);
                        stack.push(a);
                    }
                    Inst::Jmp(a) => stack.push(a),
                    Inst::Open(_) => stack.push(pc + 1),
                    Inst::Close(..) => {
                        if stop != Some(pc) {
                            stack.push(pc + 1);
                        }
                    }
                    Inst::Assert(a) => {
                        if s.assert_check(a, from + p, start) != Check::Fail {
                            stack.push(pc + 1);
                        }
                    }
                    Inst::Unit(u) => {
                        if let Some(l) = s.unit_len(u, from + p) {
                            if p + l < rows {
                                seeds[p + l].push(pc + 1);
                            }
                        }
                    }
                    Inst::Backref(_) | Inst::Match => {}
                }
            }
        }
        table
    }

    /// The register that holds the instruction that closed group `g` last.
    #[inline]
    fn closer_slot(&self, g: usize) -> usize {
        3 * (self.s.prog.ngroups + 1) + g
    }

    /// The register that holds the position of the empty iteration that last closed group `g`
    /// and gave its earlier value back (else `NONE`): a back-reference then sees an empty group
    /// at that position, though the group is reported with the earlier value.
    #[inline]
    fn empty_slot(&self, g: usize) -> usize {
        4 * (self.s.prog.ngroups + 1) + g
    }

    /// The register that holds the instruction of that empty iteration.
    #[inline]
    fn empty_closer_slot(&self, g: usize) -> usize {
        5 * (self.s.prog.ngroups + 1) + g
    }

    /// Whether, inside a group that its back-reference will take again after it, `pos` is so far from the
    /// start of the group that the text that is left cannot hold what it has taken.
    #[inline(always)]
    fn cannot_hold_backref(&self, pos: usize) -> bool {
        self.s.prog.prune_groups.iter().any(|&g| {
            let (a, b) = (self.caps[2 * g], self.caps[2 * g + 1]);
            a != NONE && b == NONE && pos * 2 > a + self.s.hay.len()
        })
    }

    fn backref_len(&self, g: usize, pos: usize) -> Option<usize> {
        let (a, b) = (self.caps[2 * g], self.caps[2 * g + 1]);
        if a == NONE || b == NONE || self.caps[self.mid_slot(g)] == 1 {
            return None;
        }
        if self.s.prog.quirks && self.caps[self.empty_slot(g)] != NONE {
            return Some(0);
        }
        let hay = self.s.hay;
        let sub = &hay[a..b];
        if !self.s.icase {
            return hay[pos..].starts_with(sub).then_some(sub.len());
        }
        if self.s.sb {
            let end = pos + sub.len();
            let same = |x: &u8, y: &u8| {
                x == y || crate::locale::byte_upper(*x) == crate::locale::byte_upper(*y)
            };
            return (end <= hay.len() && hay[pos..end].iter().zip(sub).all(|(x, y)| same(x, y)))
                .then_some(sub.len());
        }
        if !self.s.utf8 {
            let end = pos + sub.len();
            return (end <= hay.len() && hay[pos..end].eq_ignore_ascii_case(sub))
                .then_some(sub.len());
        }
        // `--glibc-compat`: glibc does not match a back-reference under `I` to a group of one
        // letter whose capital takes more bytes than the letter, when the text is the same letter
        // (`ɐɐ`: U+0250 has two bytes, U+2C6F three; the capital after the letter, `ɐⱯ`, matches).
        if self.s.glibc {
            if let Some((c, l)) = self.s.dec(a) {
                if a + l == b && hay[pos..].starts_with(&hay[a..b]) {
                    let u = self.s.upper(c);
                    let ul = if self.s.mb {
                        let mut buf = [0u8; 16];
                        crate::locale::mb_encode(u, &mut buf).unwrap_or(l)
                    } else {
                        u.len_utf8()
                    };
                    if ul > l {
                        return None;
                    }
                }
            }
        }
        let (mut i, mut j) = (a, pos);
        while i < b {
            match (self.s.dec(i), self.s.dec(j)) {
                (Some((c1, l1)), Some((c2, l2))) => {
                    // (Two sequences beyond Unicode are one stand-in character each: compare the bytes.)
                    if c1 == super::charset::BEYOND_UNICODE
                        && hay[i..i + l1] != hay[j..j + l2]
                        && hay[i] >= 0xf4
                    {
                        return None;
                    }
                    if c1 != c2 && self.s.upper(c1) != self.s.upper(c2) {
                        return None;
                    }
                    i += l1;
                    j += l2;
                }
                _ => {
                    if j >= hay.len() || hay[i] != hay[j] {
                        return None;
                    }
                    i += 1;
                    j += 1;
                }
            }
        }
        Some(j - pos)
    }

    /// Runs from `start`. With `target = Some(e)`, returns as soon as the
    /// first path in priority order reaches `Match` at `e`, leaving its
    /// registers in `caps`. With `None`, explores every path and returns the
    /// longest end.
    fn run(&mut self, start: usize, target: Option<usize>) -> Option<usize> {
        if !self.s.prog.has_backrefs {
            self.lazy = false;
            return self.run_once(start, target);
        }
        let span = target.unwrap_or(self.s.hay.len()).saturating_sub(start) + 1;
        self.lazy = true;
        self.over = false;
        self.budget = LAZY_FACTOR * span as u64 * self.s.prog.insts.len() as u64;
        let before = (self.refused, self.steps);
        self.run_steps0 = self.steps;
        let found = self.run_once(start, target);
        if !self.over {
            return found;
        }
        // Over the budget: the walk is costly, so it is worth asking the loosened pattern (it takes time
        // linear in the text, and its automata are not built before): where can a match start, and
        // how far can it reach? A match of the original starts no earlier and ends no later.
        if let (Some(loose), None) = (self.s.loose, target) {
            let (ls, le) = match self.known {
                Some((from, ls, le)) if from <= start && start <= ls => (ls, le),
                _ => match loose.leftmost_longest(self.s.hay, start, self.s.address) {
                    None => {
                        self.none_after = true;
                        return None;
                    }
                    Some((ls, le)) => {
                        self.known = Some((start, ls, le));
                        (ls, le)
                    }
                },
            };
            if self.s.loose_full {
                if ls > start {
                    self.skip_to = Some(ls);
                    return None;
                }
                self.ceiling = Some(le);
            }
        }
        // The same walk again, now with the memo.
        self.lazy = false;
        self.over = false;
        self.refused = before.0;
        self.run_steps0 = self.steps;
        self.run_once(start, target)
    }

    fn run_once(&mut self, start: usize, target: Option<usize>) -> Option<usize> {
        let prog = self.s.prog;
        self.caps.fill(NONE);
        self.snap.fill(NONE);
        self.trail.clear();
        self.stack.clear();
        self.memo_set.clear();
        self.viable.clear();
        self.big = false;
        self.hit = false;
        self.hit_unset = false;
        self.unset_path = false;
        self.reach = None;
        if !prog.has_backrefs {
            let e = target.expect("only searched with back-references");
            let nbits = (e - start + 1) * prog.insts.len();
            self.base = start;
            // Very long matches of large programs: no tables (they would
            // take too much memory) and a hashed memo instead of a bitmap.
            self.big = nbits > big_table_bits();
            if !self.big {
                self.compute_viable(start, e);
                self.memo_bits.clear();
                self.memo_bits.resize(nbits.div_ceil(64), 0);
            }
        }
        let limit = target.unwrap_or(self.s.hay.len());
        let mut best: Option<usize> = None;
        self.new_segment();
        self.memo(0, start);
        self.stack.push(Choice {
            pc: 0,
            pos: start,
            trail: 0,
            seg: self.seg,
            nl: false,
            c: false,
        });
        while let Some(ch) = self.stack.pop() {
            self.undo(ch.trail);
            self.seg = ch.seg;
            let (mut pc, mut pos, mut nl, mut c) = (ch.pc, ch.pos, ch.nl, ch.c);
            loop {
                if pos > limit || !self.is_viable(pc, pos, c) {
                    break;
                }
                self.steps += 1;
                if self.lazy && self.steps - self.run_steps0 > self.budget {
                    self.over = true;
                    return None;
                }
                if prog.split_target[pc as usize] {
                    self.mark(pc);
                }
                match prog.insts[pc as usize] {
                    Inst::Unit(u) => match self.s.unit_len(u, pos) {
                        Some(l) => {
                            pos += l;
                            pc += 1;
                            nl = false;
                            c = false;
                            if self.prune && self.cannot_hold_backref(pos) {
                                break;
                            }
                            self.new_segment();
                            if !self.memo(pc, pos) {
                                break;
                            }
                        }
                        None => break,
                    },
                    Inst::Split(a, b)
                        if self.star && prog.star_unit[pc as usize].is_some() && !self.seen(a) =>
                    {
                        // A loop of one unit: the same steps as below for each unit it takes (the split,
                        // the unit, the jump back), without the marks (nothing asks about this split or its
                        // first alternative again before another unit is taken) and the dispatch.
                        let u = prog.star_unit[pc as usize].expect("a loop of one unit");
                        let after = pc + 2;
                        let ended = loop {
                            if pos > limit {
                                break true;
                            }
                            self.steps += 3;
                            if self.lazy && self.steps - self.run_steps0 > self.budget {
                                self.over = true;
                                return None;
                            }
                            // (The alternative to leave the loop is kept to come back to, unless it cannot begin
                            // with the byte at hand.)
                            let ok_b = !self.look
                                || match &prog.lookahead[b as usize] {
                                    None => true,
                                    Some(set) => self
                                        .s
                                        .hay
                                        .get(pos)
                                        .copied()
                                        .is_some_and(|x| set.contains(x)),
                                };
                            match self.s.unit_len(u, pos) {
                                None => {
                                    // The unit does not match here: the loop is left at this position.
                                    break !ok_b;
                                }
                                Some(len) => {
                                    if ok_b {
                                        self.stack.push(Choice {
                                            pc: b,
                                            pos,
                                            trail: self.trail.len(),
                                            seg: self.seg,
                                            nl,
                                            c,
                                        });
                                    }
                                    pos += len;
                                    nl = false;
                                    c = false;
                                    if self.prune && self.cannot_hold_backref(pos) {
                                        break true;
                                    }
                                    self.new_segment();
                                    if !self.memo(after, pos) {
                                        break true;
                                    }
                                }
                            }
                        };
                        if ended {
                            break;
                        }
                        pc = b;
                    }
                    Inst::Split(a, b) => {
                        // An alternative that cannot begin with the byte at hand ends at its first step:
                        // it is not followed, nor kept to come back to.
                        let (ok_a, ok_b) = if self.look {
                            let byte = self.s.hay.get(pos).copied();
                            let ok = |t: u32| match &prog.lookahead[t as usize] {
                                None => true,
                                Some(set) => byte.is_some_and(|x| set.contains(x)),
                            };
                            (ok(a), ok(b))
                        } else {
                            (true, true)
                        };
                        if self.seen(a) {
                            if self.seen(b) || !ok_b {
                                break;
                            }
                            pc = b;
                        } else if !ok_a {
                            if !ok_b {
                                break;
                            }
                            pc = b;
                        } else {
                            if ok_b {
                                self.stack.push(Choice {
                                    pc: b,
                                    pos,
                                    trail: self.trail.len(),
                                    seg: self.seg,
                                    nl,
                                    c,
                                });
                            }
                            pc = a;
                        }
                    }
                    Inst::Jmp(a) => pc = a,
                    Inst::Open(g) => {
                        let g = g as usize;
                        self.set_cap(2 * g, pos);
                        self.set_cap(2 * g + 1, NONE);
                        pc += 1;
                    }
                    Inst::Close(g, opt, mid, lk) => {
                        let g = g as usize;
                        let slot = self.mid_slot(g);
                        if self.no_empty
                            && lk == 3
                            && self.caps[2 * g] == pos
                            && self.snap[2 * g] != NONE
                        {
                            break;
                        }
                        if self.caps[2 * g] == pos {
                            if opt && self.snap[2 * g] != NONE {
                                for i in 0..self.caps.len() {
                                    let v = self.snap[i];
                                    self.set_cap(i, v);
                                }
                                if lk != 0 && prog.quirks {
                                    self.set_cap(self.empty_slot(g), pos);
                                    self.set_cap(self.empty_closer_slot(g), pc as usize);
                                }
                            } else {
                                self.set_cap(2 * g + 1, pos);
                                if prog.quirks {
                                    self.set_cap(self.empty_slot(g), NONE);
                                }
                                self.set_cap(slot, mid as usize);
                                self.set_cap(self.closer_slot(g), pc as usize);
                            }
                        } else {
                            self.set_cap(2 * g + 1, pos);
                            if prog.quirks {
                                self.set_cap(self.empty_slot(g), NONE);
                            }
                            self.set_cap(slot, mid as usize);
                            self.set_cap(self.closer_slot(g), pc as usize);
                            if prog.needs_snap {
                                for i in 0..self.caps.len() {
                                    let v = self.caps[i];
                                    self.set_snap(i, v);
                                }
                            }
                        }
                        pc += 1;
                    }
                    Inst::Assert(a) => {
                        match self.s.assert_check(a, pos, start) {
                            Check::Pass => {}
                            Check::NeedNewline if !self.strict => nl = true,
                            Check::NeedNewline | Check::Fail => break,
                        }
                        c = true;
                        pc += 1;
                    }
                    Inst::Backref(g) => {
                        // A group that can be empty but was left unset by another alternative:
                        // at the start of the match glibc refuses it, and the search fails as it
                        // does for an empty group refused by `copy_ok`.
                        let unset_empty =
                            prog.nullable_refs.get(g as usize).copied().unwrap_or(false)
                                && self.caps[2 * g as usize] == NONE;
                        if unset_empty {
                            self.refused = pos == start;
                            self.unset_path = pos == start;
                        }
                        if unset_empty || !self.copy_ok(g as usize, start, pos) {
                            // The path goes on in shadow: if it reaches a match, glibc's attempt
                            // at `start` fails although it would have found one.
                            let sh = 6 * (prog.ngroups + 1);
                            if !prog.quirks {
                                break;
                            }
                            if self.caps[sh] != 1 {
                                if !self.refused {
                                    break;
                                }
                                self.set_cap(sh, 1);
                            }
                        }
                        match if unset_empty {
                            Some(0)
                        } else {
                            self.backref_len(g as usize, pos)
                        } {
                            Some(l) => {
                                pos += l;
                                pc += 1;
                                if l > 0 {
                                    nl = false;
                                    c = false;
                                    self.new_segment();
                                    if !self.memo(pc, pos) {
                                        break;
                                    }
                                }
                            }
                            None => break,
                        }
                    }
                    Inst::Match if nl => break,
                    Inst::Match if prog.quirks && self.caps[6 * (prog.ngroups + 1)] == 1 => {
                        self.hit = true;
                        self.hit_unset |= self.unset_path;
                        break;
                    }
                    Inst::Match => {
                        match target {
                            Some(e) => {
                                if pos == e {
                                    return Some(e);
                                }
                            }
                            None => {
                                if best.is_none_or(|b| pos > b) {
                                    best = Some(pos);
                                }
                                if self.ceiling == Some(pos) {
                                    return best;
                                }
                            }
                        }
                        break;
                    }
                }
            }
        }
        best
    }
}

#[cfg(test)]
mod key_set_tests {
    use super::KeySet;
    use std::collections::HashSet;

    #[test]
    fn agrees_with_a_hash_set_across_growth_and_clears() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut set = KeySet::default();
        for round in 0..40 {
            // Keys of one length per round (what the walk makes), with many repeats.
            let stride = 1 + round % 5;
            let range = [3u64, 40, 3000][round % 3];
            let mut reference: HashSet<Vec<usize>> = HashSet::new();
            set.clear();
            for _ in 0..5000 {
                let key: Vec<usize> = (0..stride).map(|_| (next() % range) as usize).collect();
                assert_eq!(set.insert(&key), reference.insert(key.clone()), "{key:?}");
            }
        }
    }

    #[test]
    fn a_cleared_set_forgets_its_keys_without_touching_the_table() {
        let mut set = KeySet::default();
        assert!(set.insert(&[1, 2]));
        assert!(!set.insert(&[1, 2]));
        set.clear();
        assert!(set.insert(&[1, 2]));
        // The generation wraps after 2^32 clears: simulate the last step.
        set.generation = u32::MAX;
        set.clear();
        assert!(set.insert(&[1, 2]));
        assert!(!set.insert(&[1, 2]));
    }
}
