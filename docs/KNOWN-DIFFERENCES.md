# Known differences from GNU sed 4.9

ripgsed behaves like GNU sed 4.9: same output, same error messages in the C locale, same exit status (D4 in [DECISIONS.md](DECISIONS.md)).

- Where GNU sed's behavior is plainly a bug of the C library's regular expression matcher, ripgsed gives the result the definition gives by default, and reproduces the bug only with `--glibc-compat` (D10).
- The option exists for moving existing GNU sed assets that must keep producing exactly the same output; it is not needed otherwise.
- This page lists the differences and what the option reproduces.

## Intentional differences

- `--version` and `--help` print ripgsed's own text. The first line of the usage message and the `sed:` lines of option errors are the same as GNU sed's.
- Every character set the C library has is followed: UTF-8, the multibyte sets EUC-JP, Shift_JIS, GBK, GB18030, Big5, EUC-KR and EUC-TW (characters are read with `mbrtowc`), and single-byte sets such as ISO-8859-x, KOI8-R and Windows-125x (D11).
  - The classes, the case rules and the order of ranges are the locale's, as in GNU sed.
  - Only a locale that is not installed, or `C` and `POSIX`, is read as bytes.
  - Sets that were not compared with GNU sed (the Big5-HKSCS and JIS X 0213 variants) go through the same code and are expected to work, but nothing checks them.
  - GB18030 and EUC-TW (four-byte characters) were compared on a sample of the first and second bytes with `tools/locale-diff.py --sample`.
- A single record of 2 GiB or more: GNU sed stops with `regex input buffer length larger than INT_MAX` (exit status 4) when a regular expression is matched against it, because the C library measures the buffer with an `int`. ripgsed has no such limit and goes on. (Measured on GNU sed 4.9 with a sparse file of 2,147,483,647 bytes and no newline; GNU sed needed about 4 GiB of memory for it.) There is no fixture, as it would need that much memory.
- Memory use is higher: input is read in blocks of 256 KiB, and parallel runs keep several blocks in flight.

## Files edited in place

The file that `-i` writes gets the owner, the group, the permissions and the POSIX ACL of the file it replaces, as measured on GNU sed 4.9. Not covered:

- SELinux: a GNU sed built with libselinux also gives the new file the security context of the old one; ripgsed leaves the context to the system's policy. Not compared, as there was no SELinux system to measure on.
- NFSv4 ACLs are not copied (not measured).
- macOS: only the owner, the group and the mode are copied.

## The grep mode

The grep mode is compared with GNU grep 3.12 and PCRE2 10.46 (D12). Four things differ in 3.11 and are followed by switching `GNU_GREP_3_12` in `src/grep/mod.rs` (docs/GREP.md lists them and the steps).

- `--version` and `--help` print ripgsed's own text (the usage message and the option list are the same, the closing lines are not). `-u` and `--unix-byte-offsets` are invalid options, as in 3.12 (they warned in 3.11).
- The translated messages of GNU grep (`LANGUAGE=ja`) are not available: their catalogs are under the GPL, as the ones of GNU sed (the English messages are the same). The messages of the PCRE2 library are the library's.
- `-P` uses the PCRE2 library that is built with the program (10.46 at this writing), so its results and its messages are those of that version, which can differ from the version GNU grep was built with.
- A pattern in which GNU grep's DFA and the C library's matcher differ is read both ways, for the lines and for the matches. Not reproduced:
  - `-w` and `-x` are applied to the DFA as syntax (the text `)` that closes the added group), so a pattern with an unmatched `)` can select other lines under `-w` or `-x`.
  - `grep: stack overflow` for a huge nested repetition such as `((a{256}){256})`.
  - The quirks of the C library's matcher that the sed mode lists (`a?(a+)+\1`, the groups of `(c+){0,2}`), which GNU grep has too.
- The binary and encoding rules follow the pieces GNU grep reads. For a pipe the size of each read decides, which is not fixed, so a NUL that comes late in a pipe may turn the lines before it into binary data at another place than in GNU grep.
- A file name in the messages of an unreadable file or directory is the one the operand gave; the order of the files of a directory is the file system's, the same as GNU grep's.

## glibc behavior reproduced with `--glibc-compat`

GNU sed uses the regular expression matcher of the C library. Where that matcher does something no specification asks for, `--glibc-compat` (or `RIPGSED_GLIBC_COMPAT=1` in the environment) makes ripgsed do the same, so that scripts give the same output. Without it, the match is the one the definition gives (leftmost-longest, back-references as defined). The differential tests and fixtures run with the option, because they hold GNU sed's results:

- In a pattern that starts with a repetition of a single character (`b*`, `[ab]*`, `(a*)*`, `a*\+`) followed by `\B`, a match that is empty at a position where the repetition could consume a character is reported after that character. `echo ab | sed 's/b*\B/<&>/'` prints `ab<>`, not `a<>b`. It does not apply at the start of the buffer, and not to `\b`, `\<`, or `\>`. Fixture: `rgx-039`.
- A back-reference to a group inside a repetition does not see every value that POSIX allows.
  - A bounded repetition `X{m,n}` (`?` is `{0,1}`; `+`, `*`, and `{m,}` are not bounded) is expanded into copies of the group, and the group is seen only after `m` or after `n` iterations: `echo aaa | sed -E 's/(a){1,3}\1/<&>/'` prints `<aa>a`, not `<aaa>`.
  - And the value of a copy is not seen at a position where another copy of the group could also end, if that copy is an earlier one that starts no later or a later one that starts later: `(a+)+\1` on `aaaa` matches only `aa`, `(a|aa){2}\1` does not match `aaa` but matches `aaaa`, and `(a*){2}\1` never matches.
  - Two exceptions: when the body of the group cannot be empty, a copy inside an optional copy of the repetition is not hindered by a mandatory copy that starts where it does; when it can be empty, a mandatory copy is not hindered by a later optional one.
  - Where a copy could start is found by walking the pattern from the start of the match without looking at back-references, for matches up to 256 bytes and groups with up to 16 copies.
  - Fixture: `rgx-040`.
- When the group is the whole body of a loop (`*`, `+`, `{m,}`) and can be empty, a last iteration that is empty is seen by a back-reference as an empty group, although the group is reported with the value of the last non-empty iteration: `echo a | sed -E 's/(a?)*\1/<&>[\1]/'` prints `<a>[a]`, and `(a*)*\1b` matches all of `ab`.
  - The copy rule above applies to that empty iteration too, so `(a?)+b\1` matches `aab` entirely but, on `ab`, only the `b`.
  - If the body of the group is itself a repetition (`(a*)*`), the group is reported empty, and among the paths that reach the match end the first one without an empty iteration after a non-empty one gives the registers (`(a*)*\1` prints `<aa>[a]` on `aa`).
  - Fixtures: `rgx-041`, `rgx-012-backref-group-in-star-iteration`.
- When GNU sed's first attempt of a search fails because the back-reference refuses an empty group at the start of the match, the whole search fails, even if a later position would match: `(a?){2}\1` does not match `baaa` (it matches `aaa`), `(a?){2}\1b` does not match `baaab`. A refused empty group that is not at the start does not do this (`b(a?){2}\1` matches the `baaa` of `bbaaa`). Fixture: `rgx-041`.
- A back-reference to a group that can be empty, when another alternative left the group unset at the start of the match, also fails the whole search in glibc (`echo ' yy' | sed -E 's/(\<()|())\2/<&>/'` prints ` yy`: the empty alternative would match at the start, and the match at the next word start is not looked for).
  - When the pattern has an assertion and the match found at the start is empty, a path that leaves the group unset and reaches the end of the pattern fails the search too (`(\<()|())\2` on `b` prints `b`).
  - Fixture: `rgx-044`.
- A relative link target that makes the path too long: GNU sed keeps the joined path in a buffer of fixed size and cuts it (the limit is 121 bytes, 185 when the directory part is longer, and the directory part alone when that is longer still, measured on GNU sed 4.9), so `--follow-symlinks` then reads or edits a different path (`couldn't edit ...: not a regular file`). By default the whole path is used. Fixture: `cmd-059`.
- In a multibyte character set (EUC-JP, Shift_JIS, GBK, GB18030, Big5, EUC-KR, EUC-TW), `\U` or `\L` that turns a character into one the set cannot write (two EUC-JP characters of code set 3, thirty GBK characters) makes GNU sed print `case conversion produced an invalid character` and abort (a signal, no output of the buffered lines).
  - By default the character stays as it is.
  - Checked against every two-byte sequence of GBK and EUC-JP by `tools/locale-diff.py`.
- A negated bracket expression under `I` (`[^a-z]`) takes a few unassigned codes of GBK (0xfe61..0xfe6f), Shift_JIS (0x8461..0x846f, 0x9873..0x987a) and EUC-TW (sixty-five four-byte codes of plane 4) as one character, although `mbrtowc` rejects them. By default such a sequence is not a character. The sequences are found by asking the library (`locale::icase_seq`, two to four bytes, the longest wins). Checked against every sequence of those sets.
- A character that can be written in more than one way (EUC-TW: a character of the first plane as two bytes or as four with the plane prefix) is looked up in a bracket expression by the bytes it is written with, as the library does, not by the bytes `wcrtomb` makes of it: `[[=a=]]` does not hold the fullwidth `Ａ` written as `8e a1 a4 c1`. This is always on.
- A range that starts at a collating symbol (`[[.a.]-z]`) takes the first byte alone of eight Big5 codes (0xf9e9..0xf9eb, 0xf9f9..0xf9fd) and of the four-byte characters of EUC-TW that start with 0x8e, although `mbrtowc` reads them as one character: `printf '\xf9\xe9\n' | sed 's/[[.a.]-z]/X/'` prints `X` and the second byte.
  - By default ripgsed reads them as one character.
  - With the option the match ends inside the character, the rest of it (the tail) is matched by nothing, and after an empty match the search goes on one byte.
  - Found by asking the library (`LibSet::partial_len`) and checked against Big5 and EUC-TW by `tools/locale-diff.py`.
- A back-reference under `I` to a group of one letter whose capital takes more bytes than the letter does not match the same letter in glibc: `echo ɐɐ | sed 's/\(.\)\1/X/I'` prints `ɐɐ` (the `ɐ` is two bytes, the `Ɐ` three), and in Turkish locales `echo ii | sed 's/\(i\)\1/X/I'` prints `ii` (`i` is one byte, `İ` two); `ɐⱯ` and `iİ` match.
  - By default the match is the one the definition gives.
  - The rule holds for exactly the 20 letters of `C.UTF-8` with a longer capital and for the 32 letters of GB18030 (0xa8a1..0xa8bf, whose capitals have four bytes), checked on every code point.
- A byte sequence built like a UTF-8 character but not one is read by glibc's matcher as one character, in some places only, and GNU sed's first matcher decides before it.
  - A sequence above U+10FFFF (`F4 90 80 80`, up to six bytes) is a character that no class holds: `.`, `\W`, `\S`, `[^a]`, `[^[:alpha:]]`, `[^[:print:]]` and `[^[:space:]]` take it, and it is a non-word character for `\b`, `\B` and `\>`.
  - An encoded surrogate (`ED A0 80`) is taken by `.` in a pattern with no set that GNU sed takes as multibyte-aware (a range written between ends, even `[a-a]` or `[0-9]`, a class, a negated set, `\\w`, a non-ASCII character, a word assertion) and without `I`, and only where the first matcher lets the line through.
  - After an empty match in `s///g` the search goes on after the whole sequence (and after a whole valid character) when the pattern has such a set or `I`, byte by byte otherwise; surrogates are always stepped byte by byte.
  - The first matcher reads the pattern with every set it cannot decide (a range between different ends, a class other than digit, a negated set, `\w`, `\s`), every back-reference and every word assertion as any bytes (zero or more), keeps the literals, the enumerated sets (`[ab]`), a range with one end (`[a-a]`) and the sets of ASCII digits (`[0-9]`, `[[:digit:]]`), and does not let `.` take such a sequence.
  - Only if that reading matches somewhere in the line is the pattern run again as glibc reads it, and that reading finds the match.
  - So `s/./X/g` on `a`, the sequence, `b` prints `XXX` but leaves a line made of such sequences alone; `s/[a-z]./X/` takes `a` and the sequence, `s/[a-z].b/X/` does not (`.` cannot pass the sequence in the first reading, and nothing else can stand for it), and `s/[a-z].*b/X/` does. ripgsed does the same for a line that has such a sequence (`Regex::relaxed`, `charset::with_ext`); without the option the sequence is invalid bytes everywhere.
  - Fixtures: `loc-014-sequences-beyond-unicode`, `loc-014-first-matcher-and-bracket-then-dot` (47 experiments with GNU sed, found by asking another reader of the library with the license rule in mind, and checked here); 2,520 comparisons of 15 kinds of sequence, 28 patterns and 3 contexts differ in none (380 without the two readings).
- Always on, not an option: in `C.UTF-8` (the locale of the tables below) and in any other UTF-8 locale, what the classes contain, how letters change case and how a range orders its ends are the locale's, never the corrected behavior (D10, D11). In `C.UTF-8` the character classes (`[[:alpha:]]`, `\w`, ...) follow glibc's `C.utf8` tables, which are generated from the C library (`tools/gen-classes.py`) and so follow its Unicode version, not the one in Rust's standard library.

## glibc behavior that is not reproduced, even with `--glibc-compat`

These are cases where glibc's matcher gives a result that disagrees with the leftmost-longest rule or with the documented meaning of a back-reference. About 0.06% of random patterns in the differential test (`tests/regex_differential.rs`) hit one of them; ordinary patterns do not. ripgsed returns the result the definition gives.

| pattern (ERE) | text | glibc | ripgsed |
| --- | --- | --- | --- |
| `a?(a+)+\1` | `aaaaa` | match `aaaaa`, `\1` is `aa` | match `aaa`, `\1` is `a` |
| `a?(a?)+\1` | `aa` | match `aa`, `\1` is empty | match `aa`, `\1` is `a` |
| `((a?)*)x\1` | `x` | no match | match `x` |

The first is a back-reference to a group inside a repetition where something before the repetition can be empty, and the copy rule is not enough: with `a?` taking one `a` the value is seen for every length of the group, with the `a?` empty only for the shortest.

- In the second, `\1` matched through one path and the groups are reported from another.
- The third is a group that contains a loop of a group that can be empty, to which GNU sed's answers are no match or garbage.
- A group of fixed width (`(ab)+\1`) behaves as specified.
- Captures under stacked quantifiers (`((b?)+*|c){1}`) and `\B` after a repetition that does not start the pattern can also differ.
- The matrix entries are RGX-009 and RGX-012 in `compat/sed.tsv`.

With `-z`, a `$` at the start of a pattern that goes on with a negated bracket expression can hold before a newline that the match then consumes: `echo` of `a_`, a newline, and ` aAcB` with `-z -E 's/$[b-c]*[^ c]*/<&>/g'` matches the newline in GNU sed, and does not in ripgsed (a `$` that is not at the end of the record has no reason to hold there).

The same happens with `^` after something that consumed a newline: with `-z -E 's/\W^/<&>/g'` GNU sed matches the newline of `a`, a newline, and `a`.

Seen in about 1 in 2,300 random patterns each.

## UTF-8 cases of the C library that are not reproduced

- Random patterns over lines with sequences beyond Unicode and encoded surrogates (12,000 patterns, four seeds, two locales, compared with GNU sed): none differs, against 16% to 18% without the readings above. The reading is a model of what was observed, so a pattern shape the tests did not draw may still differ.
- With the `I` flag, glibc matches a pattern character against the input in one direction only: `s/В/X/I` does not match `U+1C80` although both fold to the same capital, and `[µ]` matches `Μ` and `μ`. ripgsed folds literals by the capital letter in both directions and brackets by the two cases of each character. In every other UTF-8 locale a letter or a bracket expression under `I` is the C library's, with the one rule of GNU sed's own that the small Cyrillic variants U+1C80..U+1C88 are taken only by themselves (D11), and this does not occur.
- A text of `a`, `i`, or `c` that ends in `\c` takes the newline GNU sed appends as its control character (`a x\c` writes `xJ`).
- A range that starts with an invalid collating symbol and ends with a class (`[[.space.]-[:alpha:]]`) reports `Invalid collation character`, GNU sed `Invalid range end`.
- Reading a directory that a symbolic link points to with `--follow-symlinks` names the target in the read error; GNU sed 4.9 built from the release tarball names the link, the packaged one the target (ripgsed names the target).

## Cases of other character sets that are not reproduced

These were found by comparing every byte and every two-byte (and, for EUC-JP, three-byte) sequence of the sets (`tools/locale-diff.py`) and random patterns (`tools/locale-fuzz.py`), and they concern only sequences that are not characters of the set, or exotic patterns.

- In GB18030, under `I`, GNU sed's answers for the letters 0xa8a1..0xa8bf (for example `[a-z]`, `[^0-9]`) depend on the text around the letter and vary from run to run (the same input gives different output in 24 of 40 runs), so there is nothing to match. valgrind shows why: the matcher of the library (`regexec.c`, `check_node_accept_bytes` and `transit_state`, in glibc 2.39) reads a value it has not initialized. ripgsed gives the answer of the library for the character alone.
- Messages are translated by GNU sed when a language pack for the locale is installed (`LANGUAGE=ja` with `ja_JP` on Ubuntu: `sed: -e expression #1, char 1: ` and the text that follows are printed in Japanese).
  - That covers GNU sed's own messages, from its catalog, and the messages of the C library for a bad bracket expression (`Invalid range end`, ...), from the library's catalog, both in the character set of the locale. ripgsed prints the English text, as in the `C` locale (D11), and the fixtures set `LANGUAGE=C`.
  - The catalogs are GNU's translations, which carry the license of the packages they belong to; the project does not copy anything derived from GPL code (see Provenance in ARCHITECTURE.md), so this is a limit of the license, not of the work.

## Reporting the glibc cases upstream

The back-reference and `\B` cases above reproduce with plain `regcomp`/`regexec` (`REG_EXTENDED`), without sed:

```c
regcomp(&re, "(a+)+\\1", REG_EXTENDED);   /* "aaaa": reports [0,2), the longest is [0,4) */
regcomp(&re, "(a*){2}\\1", REG_EXTENDED); /* "aaaaaa": no match, [0,6) is one */
regcomp(&re, "b*\\B", REG_EXTENDED);      /* "ab": reports the empty match at 2, not at 1 */
```

Observed with glibc 2.43 (Ubuntu 2.43-2ubuntu2.4). A report to the glibc bug tracker (component `regex`) should say that POSIX asks for the leftmost-longest match and that `\B` must hold at the position of the match.
