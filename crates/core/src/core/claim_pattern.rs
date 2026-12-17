//! What a claim pattern covers, and whether two claims collide.
//!
//! This is the one place that answers those questions. `claims stake`,
//! `claims refresh`, `claims check`, hook claims, spawn leases and session
//! occupancy all call [`overlap`], so a check can never disagree with the
//! stake it predicts.
//!
//! # The claimed set of a pattern
//!
//! A pattern is either a path pattern or a URI pattern (`scheme://...`, the
//! scheme ASCII alphanumeric; see [`is_uri`]). Its *claimed set* is:
//!
//! - **Path or URI with glob syntax**: the strings the glob matches.
//! - **Path with no glob syntax**: exactly itself, unless it ends in `/`.
//!   `src/a.rs` claims `src/a.rs` only, so it never meets `src/*.md` through
//!   an impossible `src/a.rs/x.md`.
//! - **Path with no glob syntax ending in `/`**: a directory. `src/foo/`
//!   claims `src/foo`, and every string it prefixes (`src/foo/x.rs`), not
//!   `src/foobar.rs`. `rite claims` writes the `/` when it expands a path
//!   that is an existing directory, or when the user typed one.
//! - **URI with no glob syntax**: itself and everything beneath it at a `/`
//!   boundary. `bead://p` claims `bead://p/bd-1`, and `bead://p/bd-1` does
//!   not claim `bead://p/bd-12`. A trailing `/` changes nothing.
//! - **`agent://`**: the exact string only. `agent://root` and
//!   `agent://root/sub` are distinct identities that must coexist, and no
//!   character in an `agent://` pattern is a wildcard.
//!
//! Path patterns never collide with URI patterns, and URI patterns collide
//! only within one scheme. Two patterns [`overlap`] exactly when their
//! claimed sets share a string.
//!
//! # Glob dialect
//!
//! The dialect is the one rite accepted before this module existed:
//! `globset::Glob::new` with default options, whose parser this module
//! mirrors token for token. In particular, **`*` crosses `/`**
//! (`literal_separator` is off), so `a/x*.rs` covers `a/x/y.rs`.
//!
//! | Syntax | Matches |
//! |--------|---------|
//! | `?` | any one byte, `/` included |
//! | `*` | any byte string, `/` included |
//! | `**` as a whole leading segment (`**/x`) | nothing, or anything ending in `/` |
//! | `**` as a whole trailing segment (`x/**`) | `/` then anything |
//! | `**` as a whole middle segment (`x/**/y`) | `/`, or `/` anything `/` |
//! | `**` anywhere else | same as `*` |
//! | `**` as the entire pattern | anything |
//! | `[ax]`, `[a-z]`, `[!a]`, `[^a]` | one byte in (or not in) the class |
//! | `{a,b}` | either alternative; empty alternatives are dropped |
//! | `\c` | the literal `c` |
//!
//! Matching is bytewise, as globset's is, and case-sensitive, except between
//! two Windows paths (see [`windows_path`]), which name the same file on a
//! case-insensitive volume whatever their case and are compared case-folded.
//! Class members
//! must be ASCII: globset gives a non-ASCII class member a byte-level meaning
//! nobody intends, so this module rejects it instead.
//!
//! # Invalid patterns fail closed
//!
//! A pattern that does not parse ([`validate`] says why) is rejected when
//! staked. A stored one, written by an older rite, overlaps every pattern in
//! its namespace: an advisory lock that silently stops locking is the one
//! failure this module must not have.
//!
//! # How overlap is decided
//!
//! Each pattern compiles to a small NFA over bytes; [`overlap`] searches the
//! product of the two for a reachable pair of accepting states. That is an
//! exact emptiness check of the intersection, not a heuristic.

use std::fmt;

/// Whether a pattern is a URI: a non-empty ASCII-alphanumeric scheme followed
/// by `://`.
pub fn is_uri(pattern: &str) -> bool {
    scheme(pattern).is_some()
}

fn scheme(pattern: &str) -> Option<&str> {
    let (scheme, rest) = pattern.split_once(':')?;
    (!scheme.is_empty()
        && scheme.bytes().all(|b| b.is_ascii_alphanumeric())
        && rest.starts_with("//"))
    .then_some(scheme)
}

/// Why a pattern is not a valid claim pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternError {
    UnclosedClass,
    InvalidRange(char, char),
    NonAsciiClass(char),
    UnopenedAlternates,
    UnclosedAlternates,
    DanglingEscape,
}

impl fmt::Display for PatternError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnclosedClass => write!(f, "unclosed character class; missing ']'"),
            Self::InvalidRange(lo, hi) => write!(f, "invalid range '{lo}-{hi}'"),
            Self::NonAsciiClass(c) => {
                write!(f, "non-ASCII character '{c}' in a character class")
            }
            Self::UnopenedAlternates => write!(f, "unopened alternate group; missing '{{'"),
            Self::UnclosedAlternates => write!(f, "unclosed alternate group; missing '}}'"),
            Self::DanglingEscape => write!(f, "dangling '\\'"),
        }
    }
}

impl std::error::Error for PatternError {}

/// Check that `pattern` can be staked. `agent://` patterns are exact strings
/// and always valid.
pub fn validate(pattern: &str) -> Result<(), PatternError> {
    if scheme(pattern) == Some("agent") {
        return Ok(());
    }
    parse(pattern).map(|_| ())
}

/// Escape `s` so every character is literal: the claimed set of the result
/// is `s` itself, and everything beneath it when `s` ends in `/`.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '{' | '}' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Whether `pattern` is a Windows file path: a drive (`C:/...`), and on
/// Windows also a UNC share (`//server/share/...`). Two of them compare
/// case-insensitively, as the files they name do; URIs and Unix paths keep
/// comparing case-sensitively. A drive path counts on every platform, so a
/// claim synced from a Windows machine overlaps the same way everywhere.
pub fn windows_path(pattern: &str) -> bool {
    let b = pattern.as_bytes();
    let drive = b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && b[2] == b'/'
        && b.get(3) != Some(&b'/');
    drive || (cfg!(windows) && pattern.starts_with("//"))
}

/// Whether `path` is in the claimed set of `pattern`.
pub fn matches(pattern: &str, path: &str) -> bool {
    let fold = windows_path(pattern) && windows_path(path);
    match compare(pattern, path) {
        Compare::Disjoint => false,
        Compare::Exact => pattern == path,
        Compare::Glob => match claimed(pattern, fold) {
            Ok(nfa) if fold => {
                let path: String = path.chars().map(crate::platform::filename_upper).collect();
                intersect(&nfa, &Nfa::exact(&path))
            }
            Ok(nfa) => intersect(&nfa, &Nfa::exact(path)),
            Err(_) => true,
        },
    }
}

/// Whether the claimed sets of `a` and `b` share a string. Symmetric.
pub fn overlap(a: &str, b: &str) -> bool {
    let fold = windows_path(a) && windows_path(b);
    match compare(a, b) {
        Compare::Disjoint => false,
        Compare::Exact => a == b,
        Compare::Glob => match (claimed(a, fold), claimed(b, fold)) {
            (Ok(a), Ok(b)) => intersect(&a, &b),
            _ => true,
        },
    }
}

enum Compare {
    Disjoint,
    Exact,
    Glob,
}

/// Namespace rules, decided before any glob is parsed.
fn compare(a: &str, b: &str) -> Compare {
    match (scheme(a), scheme(b)) {
        (None, None) => Compare::Glob,
        (Some(x), Some(y)) if x == y && x == "agent" => Compare::Exact,
        (Some(x), Some(y)) if x == y => Compare::Glob,
        _ => Compare::Disjoint,
    }
}

// ---------------------------------------------------------------------------
// Parsing: a port of globset 0.4's `Parser`, default options.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Token {
    Literal(char),
    Any,
    ZeroOrMore,
    /// `**/` at the start: `(?:/?|.*/)`.
    RecursivePrefix,
    /// `/**` at the end: `/.*`.
    RecursiveSuffix,
    /// `/**/` in the middle: `(?:/|/.*/)`.
    RecursiveZeroOrMore,
    Class(ByteSet),
    Alternates(Vec<Vec<Token>>),
}

fn parse(glob: &str) -> Result<Vec<Token>, PatternError> {
    parse_with_case(glob, false)
}

fn parse_with_case(glob: &str, fold: bool) -> Result<Vec<Token>, PatternError> {
    let mut p = Parser {
        fold,
        chars: glob.chars().peekable(),
        prev: None,
        cur: None,
        open: Vec::new(),
        branches: vec![Vec::new()],
    };
    while let Some(c) = p.bump() {
        match c {
            '?' => p.push(Token::Any),
            '*' => p.star(),
            '[' => p.class()?,
            '{' => {
                p.open.push(p.branches.len());
                p.branches.push(Vec::new());
            }
            '}' => {
                let start = p.open.pop().ok_or(PatternError::UnopenedAlternates)?;
                let alternates = p.branches.drain(start..).collect();
                p.push(Token::Alternates(alternates));
            }
            ',' if !p.open.is_empty() => p.branches.push(Vec::new()),
            '\\' => {
                let c = p.bump().ok_or(PatternError::DanglingEscape)?;
                p.push(Token::Literal(c));
            }
            c => p.push(Token::Literal(c)),
        }
    }
    if p.branches.len() > 1 {
        return Err(PatternError::UnclosedAlternates);
    }
    Ok(p.branches.pop().unwrap_or_default())
}

struct Parser<'a> {
    fold: bool,
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    prev: Option<char>,
    cur: Option<char>,
    /// Index into `branches` where each open `{` group starts.
    open: Vec<usize>,
    /// Token lists being built; tokens go to the last one. Never empty.
    branches: Vec<Vec<Token>>,
}

impl Parser<'_> {
    fn bump(&mut self) -> Option<char> {
        self.prev = self.cur;
        self.cur = self.chars.next();
        self.cur
    }

    fn peek(&mut self) -> Option<char> {
        self.chars.peek().copied()
    }

    fn tokens(&mut self) -> &mut Vec<Token> {
        let last = self.branches.len() - 1;
        &mut self.branches[last]
    }

    fn push(&mut self, token: Token) {
        if self.fold
            && let Token::Literal(c) = token
        {
            self.tokens()
                .push(Token::Literal(crate::platform::filename_upper(c)));
            return;
        }
        self.tokens().push(token);
    }

    /// Called with `*` just consumed. The quirks (which `**` are recursive,
    /// what a popped token becomes) are globset's; keeping them is what
    /// keeps stored claims meaning what they meant.
    fn star(&mut self) {
        let prev = self.prev;
        if self.peek() != Some('*') {
            self.push(Token::ZeroOrMore);
            return;
        }
        self.bump();
        if self.tokens().is_empty() {
            if self.peek().is_some_and(|c| c != '/') {
                self.push(Token::ZeroOrMore);
                self.push(Token::ZeroOrMore);
            } else {
                self.push(Token::RecursivePrefix);
                self.bump();
            }
            return;
        }
        if prev != Some('/')
            && (self.branches.len() <= 1 || (prev != Some(',') && prev != Some('{')))
        {
            self.push(Token::ZeroOrMore);
            self.push(Token::ZeroOrMore);
            return;
        }
        let suffix = match self.peek() {
            None => {
                self.bump();
                true
            }
            Some(',' | '}') if self.branches.len() >= 2 => true,
            Some('/') => {
                self.bump();
                false
            }
            _ => {
                self.push(Token::ZeroOrMore);
                self.push(Token::ZeroOrMore);
                return;
            }
        };
        let replaced = match self.tokens().pop() {
            Some(Token::RecursivePrefix) => Token::RecursivePrefix,
            Some(Token::RecursiveSuffix) => Token::RecursiveSuffix,
            _ if suffix => Token::RecursiveSuffix,
            _ => Token::RecursiveZeroOrMore,
        };
        self.push(replaced);
    }

    /// Called with `[` just consumed.
    fn class(&mut self) -> Result<(), PatternError> {
        let negated = matches!(self.peek(), Some('!' | '^'));
        if negated {
            self.bump();
        }
        let mut ranges: Vec<(char, char)> = Vec::new();
        let mut first = true;
        let mut in_range = false;
        loop {
            let c = self.bump().ok_or(PatternError::UnclosedClass)?;
            match c {
                ']' if !first => break,
                '-' if first => ranges.push(('-', '-')),
                '-' if in_range => {
                    extend_range(&mut ranges, '-')?;
                    in_range = false;
                }
                '-' => in_range = true,
                c => {
                    if in_range {
                        extend_range(&mut ranges, c)?;
                    } else {
                        ranges.push((c, c));
                    }
                    in_range = false;
                }
            }
            first = false;
        }
        if in_range {
            ranges.push(('-', '-'));
        }
        let mut set = ByteSet::EMPTY;
        for (lo, hi) in ranges {
            for c in [lo, hi] {
                if !c.is_ascii() {
                    return Err(PatternError::NonAsciiClass(c));
                }
            }
            set.insert_range(lo as u8, hi as u8);
            // Fold members, never range endpoints: [Z-a] also spans
            // punctuation. Include both cases before applying negation.
            if self.fold {
                for b in lo as u8..=hi as u8 {
                    let other = if b.is_ascii_uppercase() {
                        b.to_ascii_lowercase()
                    } else {
                        b.to_ascii_uppercase()
                    };
                    set.insert_range(other, other);
                }
            }
        }
        self.push(Token::Class(if negated { set.complement() } else { set }));
        Ok(())
    }
}

/// Extend the last range's upper bound, as globset does (so `[a-c-e]` is
/// `[a-e]`).
fn extend_range(ranges: &mut [(char, char)], hi: char) -> Result<(), PatternError> {
    // `in_range` is only set once a range exists.
    let last = ranges.last_mut().ok_or(PatternError::UnclosedClass)?;
    last.1 = hi;
    if last.1 < last.0 {
        return Err(PatternError::InvalidRange(last.0, last.1));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Automata
// ---------------------------------------------------------------------------

/// A set of bytes, one bit each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ByteSet([u64; 4]);

impl ByteSet {
    const EMPTY: ByteSet = ByteSet([0; 4]);
    const ALL: ByteSet = ByteSet([u64::MAX; 4]);

    fn single(b: u8) -> Self {
        let mut set = Self::EMPTY;
        set.insert_range(b, b);
        set
    }

    fn insert_range(&mut self, lo: u8, hi: u8) {
        for b in lo..=hi {
            self.0[usize::from(b / 64)] |= 1 << (b % 64);
        }
    }

    fn complement(self) -> Self {
        let [a, b, c, d] = self.0;
        ByteSet([!a, !b, !c, !d])
    }

    fn intersects(&self, other: &ByteSet) -> bool {
        (0..4).any(|i| self.0[i] & other.0[i] != 0)
    }
}

#[derive(Debug, Clone, Copy)]
enum State {
    /// Consume one byte in the set, then go to the state.
    Byte(ByteSet, usize),
    /// Go to either state without consuming input.
    Split(usize, usize),
    Accept,
}

/// A byte NFA. Every `Split` edge leads to an earlier state or to a `Byte`
/// state, so there are no epsilon cycles.
struct Nfa {
    states: Vec<State>,
    start: usize,
}

impl Nfa {
    /// Accepts exactly `s`.
    fn exact(s: &str) -> Nfa {
        let mut nfa = Nfa::new();
        let accept = nfa.push(State::Accept);
        nfa.start = nfa.literal(s.as_bytes(), accept);
        nfa
    }

    fn new() -> Nfa {
        Nfa {
            states: Vec::new(),
            start: 0,
        }
    }

    fn push(&mut self, state: State) -> usize {
        self.states.push(state);
        self.states.len() - 1
    }

    fn byte(&mut self, b: u8, next: usize) -> usize {
        self.push(State::Byte(ByteSet::single(b), next))
    }

    fn literal(&mut self, bytes: &[u8], mut next: usize) -> usize {
        for &b in bytes.iter().rev() {
            next = self.byte(b, next);
        }
        next
    }

    /// `.*` then `next`.
    fn any_star(&mut self, next: usize) -> usize {
        let split = self.push(State::Accept); // patched below
        let byte = self.push(State::Byte(ByteSet::ALL, split));
        self.states[split] = State::Split(byte, next);
        split
    }

    /// Compile `tokens` then `next`, back to front so every state is built
    /// knowing its successor.
    fn sequence(&mut self, tokens: &[Token], mut next: usize) -> usize {
        for token in tokens.iter().rev() {
            next = self.token(token, next);
        }
        next
    }

    fn token(&mut self, token: &Token, next: usize) -> usize {
        match token {
            Token::Literal(c) => self.literal(c.encode_utf8(&mut [0; 4]).as_bytes(), next),
            Token::Any => self.push(State::Byte(ByteSet::ALL, next)),
            Token::ZeroOrMore => self.any_star(next),
            Token::RecursivePrefix => {
                let slash = self.byte(b'/', next);
                let star = self.any_star(slash);
                self.push(State::Split(next, star))
            }
            Token::RecursiveSuffix => {
                let star = self.any_star(next);
                self.byte(b'/', star)
            }
            Token::RecursiveZeroOrMore => {
                let slash = self.byte(b'/', next);
                let star = self.any_star(slash);
                let either = self.push(State::Split(next, star));
                self.byte(b'/', either)
            }
            Token::Class(set) => self.push(State::Byte(*set, next)),
            Token::Alternates(branches) => {
                // globset renders an empty alternative as nothing and drops
                // it (`x{a,}` matches `xa` only); a group with no rendered
                // alternative matches the empty string.
                let mut start = None;
                for branch in branches.iter().filter(|b| !renders_empty(b)) {
                    let s = self.sequence(branch, next);
                    start = Some(match start {
                        None => s,
                        Some(other) => self.push(State::Split(s, other)),
                    });
                }
                start.unwrap_or(next)
            }
        }
    }
}

fn renders_empty(tokens: &[Token]) -> bool {
    tokens.iter().all(|t| match t {
        Token::Alternates(branches) => branches.iter().all(|b| renders_empty(b)),
        _ => false,
    })
}

/// The NFA for the glob alone, without the directory rule.
fn glob(tokens: &[Token], nfa: &mut Nfa, accept: usize) -> usize {
    // globset special-cases a pattern that is exactly `**` (or `**/`).
    if let [Token::RecursivePrefix] = tokens {
        return nfa.any_star(accept);
    }
    nfa.sequence(tokens, accept)
}

/// The NFA for the claimed set of a non-`agent://` pattern.
fn claimed(pattern: &str, fold: bool) -> Result<Nfa, PatternError> {
    let mut tokens = parse_with_case(pattern, fold)?;
    let mut nfa = Nfa::new();
    let accept = nfa.push(State::Accept);
    let literal = !tokens.is_empty() && tokens.iter().all(|t| matches!(t, Token::Literal(_)));
    let directory = literal && matches!(tokens.last(), Some(Token::Literal('/')));
    let tail = if directory || (literal && is_uri(pattern)) {
        // `d/` is `d`, or `d/` and anything; a URI literal `u` is `u`, or
        // `u/` and anything.
        if directory {
            tokens.pop();
        }
        let star = nfa.any_star(accept);
        let slash = nfa.byte(b'/', star);
        nfa.push(State::Split(accept, slash))
    } else {
        accept
    };
    nfa.start = glob(&tokens, &mut nfa, tail);
    Ok(nfa)
}

/// Whether some byte string is accepted by both automata: a depth-first
/// search of the product automaton for a pair of accepting states.
fn intersect(a: &Nfa, b: &Nfa) -> bool {
    let width = b.states.len();
    let mut seen = vec![false; a.states.len() * width];
    let mut stack = vec![(a.start, b.start)];
    seen[a.start * width + b.start] = true;
    while let Some((i, j)) = stack.pop() {
        // Epsilon moves are taken one side at a time; any accepting pair of
        // runs can be reordered to do that, so nothing is missed.
        let next = match (a.states[i], b.states[j]) {
            (State::Split(x, y), _) => [Some((x, j)), Some((y, j))],
            (_, State::Split(x, y)) => [Some((i, x)), Some((i, y))],
            (State::Accept, State::Accept) => return true,
            (State::Byte(s, x), State::Byte(t, y)) if s.intersects(&t) => [Some((x, y)), None],
            _ => [None, None],
        };
        for (x, y) in next.into_iter().flatten() {
            let k = x * width + y;
            if !seen[k] {
                seen[k] = true;
                stack.push((x, y));
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use globset::{Glob, GlobBuilder, GlobSetBuilder};

    #[test]
    fn windows_paths_overlap_whatever_their_case() {
        assert!(overlap("C:/repo/NewFile.rs", "C:/repo/newfile.rs"));
        assert!(overlap("c:/repo/src/*.rs", "C:/Repo/SRC/new.RS"));
        assert!(overlap("C:/Repo/**", "c:/repo/a/b"));
        assert!(matches("C:/repo/src/", "c:/REPO/src/x.rs"));
        assert!(matches("C:/repo/Σ.rs", "c:/repo/ς.rs"));
        assert!(overlap("C:/repo/Σ.*", "c:/repo/ς.rs"));
        assert!(!overlap("C:/repo/ß.rs", "C:/repo/ss.rs"));
        assert!(!overlap("C:/repo/a.rs", "C:/repo/b.rs"));
        assert!(matches("C:/repo/[Z-a]", "c:/repo/_"));
        assert!(overlap("C:/repo/[Z-a]", "c:/repo/z"));
        assert!(!overlap("C:/repo/[Z-a]", "c:/repo/b"));
        assert!(!overlap("C:/repo/[!A-Z]", "c:/repo/[a-z]"));
    }

    #[test]
    fn unix_paths_and_uris_stay_case_sensitive() {
        assert!(!overlap("/repo/NewFile.rs", "/repo/newfile.rs"));
        assert!(!overlap("bead://proj/BD-1", "bead://proj/bd-1"));
        assert!(!overlap("agent://Swift", "agent://swift"));
        assert!(!overlap("x://Swift", "x://swift"));
        assert!(!overlap("C:/repo/a.rs", "/repo/a.rs"));
    }
    use proptest::prelude::*;
    use std::sync::OnceLock;

    proptest! {
        /// `escape` makes any string a literal: exactly itself, or a
        /// directory when it ends in `/`.
        #[test]
        fn escaped_string_claims_itself(raw in "[ax/*?{}\\[\\]\\\\,!-]{1,8}") {
            let pattern = escape(&raw);
            prop_assert!(validate(&pattern).is_ok());
            prop_assert!(matches(&pattern, &raw));
            let beneath = if raw.ends_with('/') { format!("{raw}x") } else { format!("{raw}/x") };
            prop_assert_eq!(matches(&pattern, &beneath), raw.ends_with('/'));
            match raw.strip_suffix('/') {
                Some(dir) => prop_assert!(matches(&pattern, dir)),
                None => {
                    let sibling = format!("{raw}q");
                    prop_assert!(!matches(&pattern, &sibling));
                }
            }
        }
    }

    /// Glob language only (no directory rule, no namespaces), for comparing
    /// against globset.
    fn glob_matches(pattern: &str, path: &str) -> Result<bool, PatternError> {
        let tokens = parse(pattern)?;
        let mut nfa = Nfa::new();
        let accept = nfa.push(State::Accept);
        nfa.start = glob(&tokens, &mut nfa, accept);
        Ok(intersect(&nfa, &Nfa::exact(path)))
    }

    /// `Glob::new` as it behaves on Unix. globset reads `\` as a path
    /// separator on Windows by default; rite's dialect is the Unix one on
    /// every platform, where `\` escapes.
    fn unix_glob(pattern: &str) -> Result<Glob, globset::Error> {
        GlobBuilder::new(pattern).backslash_escape(true).build()
    }

    /// How rite matched a glob before this module: a one-glob `GlobSet`
    /// from `Glob::new`. `None` when globset rejects the pattern.
    fn globset(pattern: &str) -> Option<globset::GlobSet> {
        let mut builder = GlobSetBuilder::new();
        builder.add(unix_glob(pattern).ok()?);
        builder.build().ok()
    }

    /// The glob's defining regex, without `GlobSet`'s shortcuts.
    fn glob_regex(pattern: &str) -> Option<globset::GlobMatcher> {
        Some(unix_glob(pattern).ok()?.compile_matcher())
    }

    /// `GlobSet`'s basename shortcuts (`*.rs` checks the extension, `**/x`
    /// the file name) treat a final component of `..` as having no name, so
    /// they disagree with the glob's own regex on such paths. Canonical
    /// claim paths never end in `..`; this module follows the regex.
    fn ends_in_dotdot(path: &str) -> bool {
        path.rsplit('/').next() == Some("..")
    }

    /// Independent membership oracle for the claimed set: globset's regex
    /// for the glob, plus the literal rules written out by hand.
    fn oracle_member(glob: &globset::GlobMatcher, pattern: &str, path: &str) -> bool {
        let literal = !pattern.is_empty() && !pattern.contains(['*', '?', '[', '{', '\\']);
        // `d/` and a URI `u` both mean "this, or `this/` and anything".
        let root = match pattern.strip_suffix('/') {
            Some(dir) => Some(dir),
            None if pattern.contains("://") => Some(pattern),
            None => None,
        };
        let under = root.is_some_and(|r| {
            path.strip_prefix(r)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        });
        glob.is_match(path) || (literal && under)
    }

    fn cases(default: u32) -> u32 {
        std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }

    /// Every string over `alphabet` of length at most `max`.
    fn all_strings(alphabet: &[char], max: usize) -> Vec<String> {
        let mut out = vec![String::new()];
        let mut layer = vec![String::new()];
        for _ in 0..max {
            layer = layer
                .iter()
                .flat_map(|s| alphabet.iter().map(move |c| format!("{s}{c}")))
                .collect();
            out.extend(layer.iter().cloned());
        }
        out
    }

    /// Paths the overlap oracle enumerates.
    const ORACLE_ALPHABET: [char; 5] = ['a', 'x', 'y', '/', '.'];
    const ORACLE_LEN: usize = 6;

    fn oracle_paths() -> &'static [String] {
        static PATHS: OnceLock<Vec<String>> = OnceLock::new();
        PATHS.get_or_init(|| all_strings(&ORACLE_ALPHABET, ORACLE_LEN))
    }

    /// Upper bound on the non-wildcard bytes one accepting run of the
    /// claimed-set NFA consumes. Every byte of a *shortest* common witness
    /// is consumed by a non-`.*` transition on at least one side (a byte
    /// both sides consume inside `.*` loops can be deleted), so a shortest
    /// witness is no longer than `fixed(a) + fixed(b)`. Each non-`*`
    /// character contributes at most one such byte, a class exactly one,
    /// braces and commas none, and the directory rule one `/`. Counting
    /// every alternative over-approximates, which only weakens the bound.
    fn fixed(pattern: &str) -> usize {
        let mut n = 0;
        let mut chars = pattern.chars();
        while let Some(c) = chars.next() {
            match c {
                '*' | '{' | '}' | ',' => {}
                '[' => {
                    n += 1;
                    chars.by_ref().find(|&c| c == ']');
                }
                _ => n += 1,
            }
        }
        if !pattern.contains(['*', '?', '[', '{']) {
            n += 1;
        }
        n
    }

    /// Pattern atoms over the oracle alphabet. Each class intersected with
    /// any other atom's byte set is either empty or contains an alphabet
    /// byte, so a witness over all bytes implies one over the alphabet.
    fn atom() -> impl Strategy<Value = &'static str> {
        prop_oneof![
            4 => prop::sample::select(vec!["a", "x", "y", "/", "."]),
            2 => Just("*"),
            1 => Just("?"),
            1 => prop::sample::select(vec!["[ax]", "[!a]", "[.-a]"]),
            3 => prop::sample::select(vec!["**/", "/**", "/**/", "**"]),
            1 => prop::sample::select(vec!["{a,x}", "{a/,}", "{*,y}", "{x,/**}"]),
        ]
    }

    fn pattern() -> impl Strategy<Value = String> {
        let literal =
            prop::collection::vec(prop::sample::select(vec!["a", "x", "y", "/", "."]), 1..=4);
        let glob = || prop::collection::vec(atom(), 1..=3);
        prop_oneof![
            2 => literal.prop_map(|atoms| atoms.concat()),
            3 => glob().prop_map(|atoms| atoms.concat()),
            // A leading `**/` is the one recursive form that can only occur
            // first, so give it its own share.
            1 => glob().prop_map(|atoms| format!("**/{}", atoms.concat())),
        ]
    }

    /// Arbitrary strings over glob syntax, most of them weird or invalid.
    fn raw_pattern() -> impl Strategy<Value = String> {
        // `*` and `/` weighted up so `**` segments turn up often.
        let alphabet = vec![
            'a', 'x', '/', '/', '/', '*', '*', '*', '*', '?', '[', ']', '!', '^', '-', '{', '}',
            ',', '\\',
        ];
        prop::collection::vec(prop::sample::select(alphabet), 0..10)
            .prop_map(|cs| cs.into_iter().collect())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(cases(64)))]

        /// `overlap` is exact against a brute-force oracle: soundness for
        /// every pair, completeness whenever the witness bound fits the
        /// enumeration. Run for bare paths and for URIs of one scheme.
        #[test]
        fn overlap_matches_brute_force(a in pattern(), b in pattern(), uri in any::<bool>()) {
            let prefix = if uri { "s://" } else { "" };
            let (a, b) = (format!("{prefix}{a}"), format!("{prefix}{b}"));
            let (set_a, set_b) = (glob_regex(&a).unwrap(), glob_regex(&b).unwrap());
            prop_assert!(validate(&a).is_ok() && validate(&b).is_ok());

            // `matches` without re-parsing per path: the same `claimed` and
            // `intersect` it calls (its namespace step is covered below by
            // `overlap` and by the unit tests).
            let (nfa_a, nfa_b) = (claimed(&a, false).unwrap(), claimed(&b, false).unwrap());
            prop_assert_eq!(matches(&a, &a), oracle_member(&set_a, &a, &a));
            let mut witness = None;
            for suffix in oracle_paths() {
                let path = format!("{prefix}{suffix}");
                let (in_a, in_b) = (oracle_member(&set_a, &a, &path), oracle_member(&set_b, &b, &path));
                // Membership on the shorter paths keeps debug runs quick.
                if suffix.len() < ORACLE_LEN {
                    let exact = Nfa::exact(&path);
                    prop_assert_eq!(intersect(&nfa_a, &exact), in_a, "matches({:?}, {:?})", a, path);
                    prop_assert_eq!(intersect(&nfa_b, &exact), in_b, "matches({:?}, {:?})", b, path);
                }
                if in_a && in_b && witness.is_none() {
                    witness = Some(path);
                }
            }
            let got = overlap(&a, &b);
            prop_assert_eq!(got, overlap(&b, &a), "overlap not symmetric");
            if let Some(w) = witness {
                prop_assert!(got, "missed overlap of {:?} and {:?}, witness {:?}", a, b, w);
            } else if fixed(&a[prefix.len()..]) + fixed(&b[prefix.len()..]) <= ORACLE_LEN {
                prop_assert!(!got, "false overlap of {:?} and {:?}", a, b);
            }
        }

        /// The glob language is globset's: same patterns rejected, same
        /// paths matched as the glob's regex, and as the `GlobSet` rite used
        /// to call (except its `..` shortcut quirk), on every short path,
        /// glob syntax used literally included.
        #[test]
        fn glob_agrees_with_globset(p in raw_pattern()) {
            static PATHS: OnceLock<Vec<String>> = OnceLock::new();
            let paths = PATHS.get_or_init(|| all_strings(&['a', 'x', '/', '.', '*', '-'], 5));
            let (set, regex) = (globset(&p), glob_regex(&p));
            prop_assert_eq!(validate(&p).is_ok(), set.is_some(), "validity of {:?}", p);
            if let (Some(set), Some(regex)) = (set, regex) {
                for path in paths {
                    let ours = glob_matches(&p, path).unwrap();
                    prop_assert_eq!(ours, regex.is_match(path.as_str()), "{:?} on {:?}", p, path);
                    if !ends_in_dotdot(path) {
                        prop_assert_eq!(ours, set.is_match(path.as_str()), "{:?} on {:?}", p, path);
                    }
                }
            }
        }

        /// Stake/check agreement for a literal path: a file literal overlaps
        /// a pattern exactly when the pattern covers it; a directory literal
        /// when the pattern covers the directory or something beneath it.
        #[test]
        fn literal_overlap_is_membership(
            lit in prop::collection::vec(prop::sample::select(vec!["a", "x", "y", "/", "."]), 1..12),
            pat in pattern(),
        ) {
            let lit = lit.concat();
            let direct = matches(&pat, &lit);
            if direct {
                prop_assert!(overlap(&lit, &pat));
            }
            let got = overlap(&lit, &pat);
            match lit.strip_suffix('/') {
                None => prop_assert_eq!(got, direct, "{:?} vs {:?}", lit, pat),
                Some(dir) => {
                    // Beneath `lit/`, the literal side is `.*`, so a shortest
                    // witness needs at most `fixed(pat)` more bytes.
                    let bound = fixed(&pat);
                    let expected = matches(&pat, dir)
                        || oracle_paths()
                            .iter()
                            .filter(|s| s.len() <= bound)
                            .any(|s| matches(&pat, &format!("{lit}{s}")));
                    if expected || bound <= ORACLE_LEN {
                        prop_assert_eq!(got, expected, "{:?} vs {:?}", lit, pat);
                    }
                }
            }
        }

        /// Every pattern overlaps itself: a valid one claims something, an
        /// invalid one fails closed.
        #[test]
        fn overlap_is_reflexive(p in prop_oneof![raw_pattern(), pattern()]) {
            prop_assert!(overlap(&p, &p));
        }
    }

    #[test]
    fn reported_bugs() {
        // False negative: both cover a/xy.rs.
        assert!(overlap("a/x*.rs", "a/*y.rs"));
        // No overlap without a `/` boundary.
        assert!(!overlap("bead://p/bd-1", "bead://p/bd-12"));
        assert!(!overlap("src/foo", "src/foobar.rs"));
        assert!(!matches("bead://p/bd-1", "bead://p/bd-12"));
    }

    #[test]
    fn star_crosses_slash() {
        assert!(matches("a/x*.rs", "a/x/q/y.rs"));
        assert!(matches("a/?", "a//"));
        assert!(overlap("a/*.rs", "a/b/*"));
        assert!(!overlap("a/*.rs", "a/*.txt"));
    }

    #[test]
    fn directory_rule() {
        // A file literal is exact.
        assert!(matches("src/foo", "src/foo"));
        assert!(!matches("src/foo", "src/foo/bar.rs"));
        assert!(!overlap("src/a.rs", "src/*.md"));
        assert!(overlap("src/a.rs", "src/*.rs"));
        // A directory literal covers itself and its subtree, at the boundary.
        assert!(matches("src/foo/", "src/foo"));
        assert!(matches("src/foo/", "src/foo/"));
        assert!(matches("src/foo/", "src/foo/bar.rs"));
        assert!(!matches("src/foo/", "src/foobar.rs"));
        assert!(overlap("src/foo/", "src/foo/**"));
        assert!(overlap("src/", "src/**/*.rs"));
        assert!(overlap("src/foo/", "src/foo"));
        // The rule is for literal patterns only.
        assert!(!matches("src/fo?", "src/foo/bar.rs"));
        assert!(!matches("src/auth/**", "src/auth"));
        // An escaped metacharacter is literal.
        assert!(matches("src/\\*/", "src/*/x"));
        assert!(!matches("src/\\*", "src/*/x"));
        assert!(!matches("src/\\*", "src/a"));
    }

    #[test]
    fn paths_overlap() {
        assert!(matches("src/**/main.rs", "src/main.rs"));
        assert!(!matches("src/*/main.rs", "src/main.rs"));
        assert!(overlap("src/**/*.rs", "src/main.rs"));
        assert!(overlap("src/auth/**", "src/auth/login.rs"));
        assert!(!overlap("src/api/**", "tests/**"));
        assert!(overlap("src/{api,web}/**", "src/web/x"));
        assert!(!overlap("src/{api,web}/**", "src/cli/x"));
        assert!(overlap("src/[a-c]*", "src/b.rs"));
        assert!(!overlap("src/[!a-c]*", "src/b.rs"));
        assert!(matches("src/**", "src/main.rs"));
        assert!(matches("*.toml", "Cargo.toml"));
        assert!(!matches("src/**", "tests/foo.rs"));
    }

    #[test]
    fn uris() {
        assert!(overlap("bead://rite/bd-123", "bead://rite/bd-123"));
        assert!(overlap("bead://rite/*", "bead://rite/bd-123"));
        assert!(overlap("bead://rite/**", "bead://rite/bd-123"));
        assert!(overlap("bead://rite", "bead://rite/bd-123"));
        assert!(!overlap("bead://rite/bd-123", "db://rite/bd-123"));
        assert!(!overlap(
            "bead://project-a/bd-123",
            "bead://project-b/bd-456"
        ));
        assert!(!overlap("bead://other/bd-123", "bead://rite/*"));
        assert!(overlap("bone://p/bn-*", "bone://p/bn-12"));
        assert!(!overlap("spawn://hk-a/rite", "spawn://hk-a/rite-2"));
    }

    #[test]
    fn agent_is_exact() {
        assert!(overlap("agent://leader", "agent://leader"));
        assert!(!overlap("agent://leader", "agent://leader/worker-1"));
        assert!(!overlap(
            "agent://leader/worker-1",
            "agent://leader/worker-2"
        ));
        assert!(!overlap("agent://*", "agent://leader"));
        assert!(!matches("agent://leader", "agent://leader/worker-1"));
        assert!(validate("agent://[").is_ok());
    }

    #[test]
    fn paths_never_meet_uris() {
        assert!(!overlap("src/main.rs", "bead://rite/*"));
        assert!(!overlap("**", "bead://rite/x"));
        assert!(!matches("**", "bead://rite/x"));
        assert!(!matches("bead://rite/*", "src/main.rs"));
    }

    #[test]
    fn is_uri_shapes() {
        assert!(is_uri("bead://project/bd-123"));
        assert!(is_uri("port://8080"));
        assert!(is_uri("file:///home/user/file.txt"));
        assert!(!is_uri("src/main.rs"));
        assert!(!is_uri("/home/user/src/**"));
        assert!(!is_uri("*.toml"));
        assert!(!is_uri("src:file.rs"));
        assert!(!is_uri("my-scheme://x"));
        assert!(!is_uri("://x"));
    }

    #[test]
    fn invalid_patterns_fail_closed() {
        assert_eq!(validate("src/[ab"), Err(PatternError::UnclosedClass));
        assert_eq!(
            validate("src/[z-a]"),
            Err(PatternError::InvalidRange('z', 'a'))
        );
        assert_eq!(validate("src/[é]"), Err(PatternError::NonAsciiClass('é')));
        assert_eq!(validate("src/{a,b"), Err(PatternError::UnclosedAlternates));
        assert_eq!(validate("src/a}"), Err(PatternError::UnopenedAlternates));
        assert_eq!(validate("src/a\\"), Err(PatternError::DanglingEscape));
        // Collides with everything in its namespace, nothing outside it.
        assert!(overlap("src/[ab", "tests/x"));
        assert!(overlap("bead://p/[", "bead://q"));
        assert!(!overlap("bead://p/[", "db://q"));
        assert!(!overlap("src/[ab", "bead://q"));
        assert!(matches("src/[ab", "anything"));
    }

    #[test]
    fn globset_quirks_kept() {
        // Empty alternatives are dropped.
        assert!(matches("x{a,}", "xa"));
        assert!(!matches("x{a,}", "x"));
        // `**` alone, or `**/`, is everything.
        assert!(matches("**", ""));
        assert!(matches("**/", "a"));
        // `**/x` also matches `x` and `/x`.
        assert!(matches("**/x", "x"));
        assert!(matches("**/x", "/x"));
        // `**` not a whole segment is `*`.
        assert!(matches("a**b", "a/b"));
    }
}
