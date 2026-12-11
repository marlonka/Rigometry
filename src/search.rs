//! Ranked, typo-tolerant name search over a scan tree.
//!
//! The scoring (fzf-style bonuses, one-typo prefixes, char-class masks) and
//! the query language are adapted from FSearch by Noah Dunnagan
//! (<https://github.com/noahdunnagan/fsearch>, MIT). FSearch scores ASCII
//! bytes in a whole-disk macOS index; this port scores case-folded Unicode
//! names and walks the in-memory tree, so folder names below the current
//! scope count towards a match without building path strings.

use crate::storage::{self, ScanNode};

/// Positive tokens tracked in each folder's score array.
const MAX_TOKENS: usize = 8;
/// Fuzzy words this long forgive one typo.
const TYPO_MIN_LEN: usize = 5;
/// What a typo costs, so clean matches of the same quality rank first.
const TYPO_COST: i32 = 60;

const SCORE_MATCH: i32 = 16;
const GAP_START: i32 = -3;
const GAP_EXT: i32 = -1;
const BONUS_BOUNDARY: i32 = 8;
const BONUS_CAMEL: i32 = 7;
const BONUS_CONSEC: i32 = 4;

#[rustfmt::skip]
const TYPES: &[(&str, &[&str])] = &[
    ("image", &["png", "jpg", "jpeg", "gif", "heic", "heif", "webp", "tiff", "tif", "bmp", "svg", "raw", "cr2", "cr3", "nef", "arw", "dng", "psd", "ico", "avif", "jxl"]),
    ("video", &["mp4", "mov", "m4v", "mkv", "avi", "webm", "wmv", "flv", "mpg", "mpeg", "3gp", "hevc", "m2ts"]),
    ("audio", &["mp3", "m4a", "aac", "wav", "flac", "aiff", "aif", "ogg", "opus", "wma", "mid", "midi"]),
    ("doc", &["pdf", "doc", "docx", "txt", "md", "rtf", "odt", "ods", "odp", "ppt", "pptx", "xls", "xlsx", "csv", "epub", "tex"]),
    ("code", &["rs", "c", "h", "cc", "cpp", "hpp", "cs", "go", "py", "js", "mjs", "cjs", "ts", "tsx", "jsx", "java", "kt", "rb", "php", "swift", "sh", "ps1", "bat", "cmd", "lua", "sql", "html", "css", "scss", "json", "yaml", "yml", "toml", "xml", "vue", "svelte", "zig", "dart", "r", "jl", "glsl", "hlsl", "wgsl", "proto", "graphql"]),
    ("archive", &["zip", "tar", "gz", "tgz", "bz2", "xz", "7z", "rar", "zst", "lz4", "cab"]),
    ("disk", &["iso", "img", "vhd", "vhdx", "vmdk", "qcow2", "wim", "esd"]),
    ("app", &["exe", "msi", "msix", "appx", "dll", "sys"]),
    ("font", &["ttf", "otf", "woff", "woff2", "ttc", "fon"]),
];

/// What a file holds, judged by its extension. The size map colors by it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Content {
    Media,
    Document,
    Code,
    Archive,
    Program,
    Other,
}

pub fn content(name: &str) -> Content {
    let Some(extension) = extension(name) else {
        return Content::Other;
    };
    let extension = extension.to_ascii_lowercase();
    let group = TYPES
        .iter()
        .find(|(_, extensions)| extensions.contains(&extension.as_str()))
        .map(|(group, _)| *group);
    match group {
        Some("image" | "video" | "audio") => Content::Media,
        Some("doc") => Content::Document,
        Some("code") => Content::Code,
        Some("archive" | "disk") => Content::Archive,
        Some("app") => Content::Program,
        _ => Content::Other,
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Fuzzy,
    Exact,
    Prefix,
    Suffix,
}

#[derive(Clone, Debug)]
struct Token {
    text: Vec<char>,
    mask: u64,
    mode: Mode,
    negate: bool,
    /// Char classes a typo may leave out of a matching name: all but the
    /// first letter's, or none when the token takes no typos.
    loose: u64,
    /// `start_bit` of the first letter when the token takes typos.
    start: u64,
}

impl Token {
    /// Can a name with mask `m` match? Cleanly it has every char class; with
    /// a typo, a word in it starts with this token's first letter and at most
    /// one `loose` class is missing.
    #[inline(always)]
    fn fits(&self, m: u64) -> bool {
        let miss = self.mask & !m;
        (miss == 0)
            | ((((miss & !self.loose) | (miss & miss.wrapping_sub(1))) == 0)
                & (m & self.start != 0))
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    File,
    Dir,
    /// `kind:file kind:dir`: no entry is both.
    Neither,
}

#[derive(Clone, Debug, Default)]
pub struct Query {
    tokens: Vec<Token>,
    kind: Option<Kind>,
    /// None means unrestricted. An empty intersection matches no files.
    exts: Option<Vec<String>>,
    size: Option<(u64, u64)>,
    paths: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    pub id: usize,
    pub score: i32,
}

impl Query {
    /// Plain words are fuzzy; `'x` exact, `^x` prefix, `x$` suffix, `!x`
    /// exclude, `"two words"` one token. Filters: `ext:` `type:` `kind:`
    /// `size:` `path:`. A pasted absolute path (`C:\...`) is a `path:`
    /// filter, as is one starting with `/` on macOS. An unknown `key:` is
    /// searched as text. Repeated filters narrow each other.
    pub fn parse(s: &str) -> Result<Query, String> {
        let mut q = Query::default();
        for word in split_words(s) {
            let drive =
                matches!(word.as_bytes(), [d, b':', b'\\' | b'/', ..] if d.is_ascii_alphabetic());
            if drive || (cfg!(not(windows)) && word.len() > 1 && word.starts_with('/')) {
                q.paths.push(normalize_path(&word));
                continue;
            }
            if let Some((k, v)) = word.split_once(':')
                && q.filter(k, v)
                    .map_err(|_| format!("Invalid search filter: {word}"))?
            {
                continue;
            }
            for piece in word
                .split(['/', '\\'])
                .filter(|p| !p.is_empty() && !is_drive(p))
            {
                q.push_token(piece);
            }
        }
        if q.positive().count() > MAX_TOKENS {
            return Err(format!("Use at most {MAX_TOKENS} search words"));
        }
        Ok(q)
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
            && self.kind.is_none()
            && self.exts.is_none()
            && self.size.is_none()
            && self.paths.is_empty()
    }

    fn wants_dirs(&self) -> bool {
        matches!(self.kind, None | Some(Kind::Dir)) && self.exts.is_none()
    }

    fn wants_files(&self) -> bool {
        matches!(self.kind, None | Some(Kind::File))
    }

    fn push_token(&mut self, w: &str) {
        let (mut t, mut negate, mut mode) = (w, false, Mode::Fuzzy);
        if let Some(r) = t.strip_prefix('!') {
            (t, negate, mode) = (r, true, Mode::Exact);
        }
        if let Some(r) = t.strip_prefix('\'') {
            (t, mode) = (r, Mode::Exact);
        } else if let Some(r) = t.strip_prefix('^') {
            (t, mode) = (r, Mode::Prefix);
        } else if let Some(r) = t.strip_suffix('$') {
            (t, mode) = (r, Mode::Suffix);
        } else if t.contains(char::is_whitespace) {
            // A quoted phrase is meant as written, not as scattered letters.
            mode = Mode::Exact;
        }
        if t.is_empty() {
            return;
        }
        let text: Vec<char> = t.chars().map(fold).collect();
        let mask = text.iter().fold(0, |m, &c| m | char_bit(c));
        let (loose, start) = if takes_typos(&text, mode) {
            (mask & !char_bit(text[0]), start_bit(text[0]))
        } else {
            (0, 0)
        };
        self.tokens.push(Token {
            text,
            mask,
            mode,
            negate,
            loose,
            start,
        });
    }

    fn filter(&mut self, k: &str, v: &str) -> Result<bool, ()> {
        match k.to_ascii_lowercase().as_str() {
            "ext" => {
                let mut values = Vec::new();
                for e in v.split(',').map(|e| e.trim_start_matches('.')) {
                    if e.is_empty() {
                        return Err(());
                    }
                    values.push(e.chars().map(fold).collect());
                }
                self.restrict_extensions(values);
            }
            "type" => {
                let mut values = Vec::new();
                for t in v.split(',') {
                    let (_, exts) = TYPES
                        .iter()
                        .find(|(n, _)| n.eq_ignore_ascii_case(t))
                        .ok_or(())?;
                    values.extend(exts.iter().map(|&e| e.to_owned()));
                }
                self.restrict_extensions(values);
            }
            "kind" => {
                let kind = match v.to_ascii_lowercase().as_str() {
                    "file" | "f" => Kind::File,
                    "dir" | "folder" | "d" => Kind::Dir,
                    _ => return Err(()),
                };
                self.restrict_kind(kind);
            }
            "size" => {
                let (lo, hi) = range(v)?;
                let (a, b) = self.size.unwrap_or((0, u64::MAX));
                self.size = Some((a.max(lo), b.min(hi)));
            }
            "path" if v.is_empty() => return Err(()),
            "path" => self.paths.push(normalize_path(v)),
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn restrict_extensions(&mut self, mut values: Vec<String>) {
        values.sort_unstable();
        values.dedup();
        match &mut self.exts {
            Some(current) => current.retain(|ext| values.binary_search(ext).is_ok()),
            None => self.exts = Some(values),
        }
    }

    fn restrict_kind(&mut self, kind: Kind) {
        self.kind = Some(match self.kind {
            Some(other) if other != kind => Kind::Neither,
            _ => kind,
        });
    }

    pub fn files_only(&mut self) {
        self.restrict_kind(Kind::File);
    }

    fn positive(&self) -> impl Iterator<Item = &Token> {
        self.tokens.iter().filter(|t| !t.negate)
    }

    /// Every match strictly below `scope`. A name must match at least one
    /// word; the rest may match folders between `scope` and the entry, at
    /// three quarters of their score. Excluded folders prune their subtree.
    ///
    /// Scans run in id order, where a parent always precedes its children,
    /// so one linear pass sees every folder before its contents. Only
    /// folders keep state: their best score per word for descendants.
    pub fn search(&self, nodes: &[ScanNode], cache: &mut NameMasks, scope: usize) -> Vec<Hit> {
        let mut hits = Vec::new();
        self.visit(nodes, cache, scope, |hit| hits.push(hit));
        hits
    }

    /// Duplicate filtering only needs membership, so it can consume hits
    /// directly without storing or sorting a second list of search results.
    pub fn visit(
        &self,
        nodes: &[ScanNode],
        cache: &mut NameMasks,
        scope: usize,
        mut emit: impl FnMut(Hit),
    ) {
        let (wants_dirs, wants_files) = (self.wants_dirs(), self.wants_files());
        if scope >= nodes.len()
            || (!wants_dirs && !wants_files)
            || self.exts.as_ref().is_some_and(Vec::is_empty)
            || self.size.is_some_and(|(lo, hi)| lo > hi)
        {
            return;
        }
        let candidate = |node: &ScanNode| {
            (if node.is_dir { wants_dirs } else { wants_files }) && self.cheap_filters_ok(node)
        };
        let masks = if self.tokens.is_empty() {
            &[][..]
        } else {
            cache.update(nodes)
        };
        let mut name = Name::default();
        // A single positive word must match the entry itself. At the scan
        // root, neither it nor attribute-only filters need folder state.
        if scope == 0 && self.paths.is_empty() {
            match self.tokens.as_slice() {
                [] => {
                    for node in &nodes[1..] {
                        if candidate(node) {
                            emit(Hit {
                                id: node.id,
                                score: 0,
                            });
                        }
                    }
                    return;
                }
                [word] if !word.negate => {
                    for (id, node) in nodes.iter().enumerate().skip(1) {
                        if !word.fits(masks[id]) || !candidate(node) {
                            continue;
                        }
                        name.load(&node.name);
                        if let Some(score) = token_score(&name, word) {
                            emit(Hit { id, score });
                        }
                    }
                    return;
                }
                _ => {}
            }
        }
        let positive: Vec<&Token> = self.positive().collect();
        let negative: Vec<&Token> = self.tokens.iter().filter(|t| t.negate).collect();
        let all = (1u32 << positive.len()) - 1;
        const OUTSIDE: u32 = u32::MAX;
        // Folder id -> index into `folders`; OUTSIDE when not below scope
        // or excluded. Ids before the scope cannot descend from it.
        let mut slot = vec![OUTSIDE; nodes.len() - scope];
        let mut folders = vec![[None; MAX_TOKENS]];
        slot[0] = 0;
        // For `path:` filters, each folder's normalized path, parallel to
        // `folders`; entries append their own name to their parent's.
        let mut folder_paths = Vec::new();
        if !self.paths.is_empty() {
            folder_paths.push(normalize_path(
                &storage::node_path(nodes, scope).to_string_lossy(),
            ));
        }
        let mut path = String::new();
        for (id, node) in nodes.iter().enumerate().skip(scope + 1) {
            let Some(parent) = node.parent.and_then(|p| p.checked_sub(scope)) else {
                continue;
            };
            let Some(&from) = slot.get(parent).filter(|&&s| s != OUTSIDE) else {
                continue;
            };
            let inherited = folders[from as usize];
            let descend = node.is_dir && !node.children.is_empty();
            let candidate = candidate(node);
            // Entries that fail a filter need no scoring unless their name
            // counts for descendants.
            if !descend && !candidate {
                continue;
            }
            // Most names lack a letter of every word: reject on the cached
            // mask before decoding and folding them.
            let mut own = [None; MAX_TOKENS];
            if !self.tokens.is_empty() && self.tokens.iter().any(|t| t.fits(masks[id])) {
                name.load(&node.name);
                if negative.iter().any(|t| token_score(&name, t).is_some()) {
                    continue;
                }
                for (o, tok) in own.iter_mut().zip(&positive) {
                    *o = token_score(&name, tok);
                }
            }
            let (mut got, mut inherit, mut score) = (0u32, 0u32, 0i32);
            for (t, own) in own.iter().enumerate().take(positive.len()) {
                if let Some(s) = *own {
                    got |= 1 << t;
                    score += s;
                } else if let Some(s) = inherited[t] {
                    inherit |= 1 << t;
                    score += s * 3 / 4;
                }
            }
            let matched =
                candidate && (positive.is_empty() || (got != 0 && (got | inherit) == all));
            // Building the path costs most, so it runs last and only when needed.
            if !self.paths.is_empty() && (matched || descend) {
                path.clear();
                path.push_str(&folder_paths[from as usize]);
                if !path.ends_with('\\') {
                    path.push('\\');
                }
                if node.name.is_ascii() {
                    let start = path.len();
                    path.push_str(&node.name);
                    path[start..].make_ascii_lowercase();
                } else {
                    path.push_str(&node.name.to_lowercase());
                }
            }
            if matched && self.paths.iter().all(|p| path.contains(p.as_str())) {
                emit(Hit { id, score });
            }
            if descend {
                let mut best = inherited;
                for (b, o) in best.iter_mut().zip(own) {
                    *b = (*b).max(o);
                }
                slot[id - scope] = folders.len() as u32;
                folders.push(best);
                if !self.paths.is_empty() {
                    folder_paths.push(path.clone());
                }
            }
        }
    }

    /// Matching folders already include their contents. Keep only the first
    /// match on each branch so no byte occupies two areas of the size map.
    pub fn map_entries(
        &self,
        nodes: &[ScanNode],
        cache: &mut NameMasks,
        scope: usize,
    ) -> Vec<usize> {
        let mut covered = vec![false; nodes.len()];
        self.visit(nodes, cache, scope, |hit| covered[hit.id] = true);
        let mut entries = Vec::new();
        for node in nodes.iter().skip(scope.saturating_add(1)) {
            if node.parent.is_some_and(|parent| covered[parent]) {
                covered[node.id] = true;
            } else if covered[node.id] {
                entries.push(node.id);
            }
        }
        entries
    }

    fn cheap_filters_ok(&self, node: &ScanNode) -> bool {
        self.size
            .is_none_or(|(lo, hi)| (lo..=hi).contains(&node.allocated))
            && self
                .exts
                .as_ref()
                .is_none_or(|exts| ext_ok(&node.name, exts))
    }
}

/// Every entry's name mask, computed once per scan: names never change after
/// a scan delivers them, so a keystroke reads eight bytes per entry instead
/// of decoding every name. Extends as a running scan adds entries.
#[derive(Default)]
pub struct NameMasks {
    masks: Vec<u64>,
}

impl NameMasks {
    /// The owner starts a new cache with each append-only scan.
    fn update(&mut self, nodes: &[ScanNode]) -> &[u64] {
        let mut name = Name::default();
        let start = self.masks.len();
        self.masks.extend(nodes[start..].iter().map(|n| {
            ascii_mask(&n.name).unwrap_or_else(|| {
                name.load(&n.name);
                name.mask
            })
        }));
        &self.masks
    }
}

/// A name's original and case-folded chars plus its char-class mask, in
/// buffers reused across the whole tree walk.
#[derive(Default)]
struct Name {
    raw: Vec<char>,
    folded: Vec<char>,
    mask: u64,
}

impl Name {
    fn load(&mut self, s: &str) {
        self.raw.clear();
        self.folded.clear();
        let mut mask = 0;
        let mut word_start = true;
        for c in s.chars() {
            let f = fold(c);
            mask |= char_bit(f);
            // A leading dot doesn't start the first word: ".gitignore".
            if word_start && !(c == '.' && self.raw.is_empty() && s.len() > 1) {
                mask |= start_bit(f);
                word_start = false;
            }
            word_start |= word_break(c);
            self.raw.push(c);
            self.folded.push(f);
        }
        self.mask = mask;
    }

    fn len(&self) -> i32 {
        self.raw.len().min(80) as i32
    }
}

/// `Name::mask` straight from the bytes of an ASCII name; None otherwise,
/// since Unicode case folding can move a char into another class.
#[inline]
fn ascii_mask(s: &str) -> Option<u64> {
    const BITS: [u64; 128] = {
        let mut table = [0; 128];
        let mut b = 0;
        while b < 128 {
            table[b] = char_bit(b as u8 as char);
            b += 1;
        }
        table
    };
    if !s.is_ascii() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut mask = bytes.iter().fold(0, |m, &b| m | BITS[b as usize]);
    let off = (bytes.len() > 1 && bytes[0] == b'.') as usize;
    if let Some(&b) = bytes.get(off) {
        mask |= start_bit(b as char);
    }
    for pair in bytes.windows(2).filter(|pair| word_break(pair[0] as char)) {
        mask |= start_bit(pair[1] as char);
    }
    Some(mask)
}

#[cfg(test)]
fn named(s: &str) -> Name {
    let mut n = Name::default();
    n.load(s);
    n
}

fn takes_typos(text: &[char], mode: Mode) -> bool {
    mode == Mode::Fuzzy && text.len() >= TYPO_MIN_LEN
}

/// Lowercase with Windows separators, so `path:a/b` finds `A\B`.
fn normalize_path(p: &str) -> String {
    p.to_lowercase().replace('/', "\\")
}

fn is_drive(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// Split on spaces, keeping "double quoted" runs together.
fn split_words(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut quoted) = (Vec::new(), String::new(), false);
    for c in s.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// `>x`, `>=x`, `<x`, `<=x`, `a..b` or exactly `x`, in bytes.
fn range(v: &str) -> Result<(u64, u64), ()> {
    if let Some(r) = v.strip_prefix(">=") {
        return Ok((parse_size(r)?, u64::MAX));
    }
    if let Some(r) = v.strip_prefix('>') {
        return Ok((parse_size(r)?.checked_add(1).ok_or(())?, u64::MAX));
    }
    if let Some(r) = v.strip_prefix("<=") {
        return Ok((0, parse_size(r)?));
    }
    if let Some(r) = v.strip_prefix('<') {
        return Ok((0, parse_size(r)?.checked_sub(1).ok_or(())?));
    }
    if let Some((a, b)) = v.split_once("..") {
        let (a, b) = (parse_size(a)?, parse_size(b)?);
        return if a <= b { Ok((a, b)) } else { Err(()) };
    }
    let x = parse_size(v)?;
    Ok((x, x))
}

/// Units as the rest of the app labels them: `k` `m` `g` `t` and the IEC
/// `kib`..`tib` are binary, matching the table; SI `kb`..`tb` are decimal.
pub(crate) fn parse_size(s: &str) -> Result<u64, ()> {
    let end = s
        .find(|c: char| !c.is_ascii_digit() && !matches!(c, '.' | ','))
        .unwrap_or(s.len());
    let unit: u64 = match s[end..].to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kib" => 1 << 10,
        "m" | "mib" => 1 << 20,
        "g" | "gib" => 1 << 30,
        "t" | "tib" => 1 << 40,
        "kb" => 1_000,
        "mb" => 1_000_000,
        "gb" => 1_000_000_000,
        "tb" => 1_000_000_000_000,
        _ => return Err(()),
    };
    let number = &s[..end];
    let (whole, fraction) = number.split_once(['.', ',']).unwrap_or((number, ""));
    // Refuse ambiguous English thousands separators such as 1,000.
    if (whole.is_empty() && fraction.is_empty())
        || (number.contains(',') && fraction.len() == 3)
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(());
    }
    let whole = if whole.is_empty() {
        0
    } else {
        whole.parse::<u64>().map_err(|_| ())?
    };
    // Multiply the fractional digits from right to left, retaining tenths
    // of a byte for rounding. The carry never exceeds ten times the unit.
    let tenths = fraction.bytes().rev().fold(0, |carry, digit| {
        u64::from(digit - b'0') * unit + carry / 10
    });
    whole
        .checked_mul(unit)
        .and_then(|n| n.checked_add((tenths + 5) / 10))
        .ok_or(())
}

/// A leading dot alone does not give a hidden file an extension.
fn extension(name: &str) -> Option<&str> {
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty()).then_some(ext)
}

fn ext_ok(name: &str, exts: &[String]) -> bool {
    let Some(ext) = extension(name) else {
        return false;
    };
    if ext.is_ascii() {
        exts.iter().any(|e| ext.eq_ignore_ascii_case(e))
    } else {
        let folded = ext.chars().map(fold).collect::<String>();
        exts.binary_search(&folded).is_ok()
    }
}

/// Simple case folding; a char whose lowercase is several chars stays as is.
#[inline(always)]
fn fold(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

#[inline]
const fn char_bit(c: char) -> u64 {
    match c {
        'a'..='z' => 1 << (c as u32 - 'a' as u32),
        'A'..='Z' => 1 << (c as u32 - 'A' as u32),
        '0'..='9' => 1 << (26 + c as u32 - '0' as u32),
        '.' => 1 << 36,
        '-' | '_' => 1 << 37,
        ' ' => 1 << 38,
        '\u{80}'.. => 1 << 39,
        _ => 1 << 40,
    }
}

/// Characters after which a new word starts for typo tolerance: file names
/// separate words with spaces, underscores and hyphens alike.
#[inline]
fn word_break(c: char) -> bool {
    matches!(c, ' ' | '_' | '-')
}

/// The mask bit for a word starting with `c` (bits 41..64).
#[inline]
fn start_bit(c: char) -> u64 {
    1 << (41 + fold(c) as u32 % 23)
}

#[derive(Clone, Copy, PartialEq)]
enum Class {
    Lower,
    Upper,
    Digit,
    Delim,
    Other,
}

#[inline(always)]
fn class(c: char) -> Class {
    match c {
        ' ' | '_' | '-' | '.' | '/' | '\\' | '(' | ')' | '[' | ']' | ',' | '+' | '@' => {
            Class::Delim
        }
        c if c.is_ascii_digit() => Class::Digit,
        c if c.is_uppercase() => Class::Upper,
        c if c.is_alphabetic() => Class::Lower,
        _ => Class::Other,
    }
}

#[inline(always)]
fn bonus(prev: Class, cur: Class) -> i32 {
    match (prev, cur) {
        (Class::Delim, c) if c != Class::Delim => BONUS_BOUNDARY,
        (Class::Lower, Class::Upper) | (Class::Lower | Class::Upper, Class::Digit) => BONUS_CAMEL,
        _ => 0,
    }
}

fn find(s: &[char], c: char) -> Option<usize> {
    s.iter().position(|&x| x == c)
}

fn rfind(s: &[char], c: char) -> Option<usize> {
    s.iter().rposition(|&x| x == c)
}

/// Where the stem ends: the last dot, unless it is a leading one.
fn stem(name: &Name, off: usize) -> usize {
    rfind(&name.raw, '.')
        .filter(|&p| p > off)
        .unwrap_or(name.raw.len())
}

/// 1 when a name's leading dot should be skipped: the name is a dotfile and
/// the query does not type the dot itself.
fn leading_dot(raw: &[char], q: &[char]) -> usize {
    (raw.len() > 1 && raw[0] == '.' && q.first() != Some(&'.')) as usize
}

/// fzf-v1 style: leftmost-ending match, shrunk from the right, then scored
/// with boundary/camel/consecutive bonuses. Whole-name, stem and prefix
/// matches add up to `cap`.
fn fuzzy_score(name: &Name, q: &[char], cap: i32) -> Option<i32> {
    let (raw, folded) = (&name.raw, &name.folded);
    let mut end = 0;
    let mut from = 0;
    for &c in q {
        end = from + find(&folded[from..], c)?;
        from = end + 1;
    }
    let mut start = end + 1;
    for &c in q.iter().rev() {
        start = rfind(&folded[..start], c)?;
    }
    let mut score = 0;
    let (mut at, mut first_bonus) = (start, 0);
    for (k, &c) in q.iter().enumerate() {
        let mut run = false;
        if k > 0 {
            let last = at;
            at = last + 1 + find(&folded[last + 1..=end], c)?;
            run = at == last + 1;
            if !run {
                score += GAP_START + (at - last - 2) as i32 * GAP_EXT;
            }
        }
        let prev = if at == 0 {
            Class::Delim
        } else {
            class(raw[at - 1])
        };
        let mut b = bonus(prev, class(raw[at]));
        if run {
            if b >= BONUS_BOUNDARY && b > first_bonus {
                first_bonus = b;
            }
            b = b.max(first_bonus).max(BONUS_CONSEC);
        } else {
            first_bonus = b;
        }
        score += SCORE_MATCH + if k == 0 { b * 2 } else { b };
    }
    // A leading dot doesn't count: "gitignore" means ".gitignore", and so
    // does ".gitignore" itself.
    let off = leading_dot(raw, q);
    let contiguous = end + 1 - start == q.len();
    let placed = if start == off && contiguous && end + 1 == raw.len() {
        100
    } else if start == off && contiguous && end + 1 == stem(name, off) {
        80
    } else if start == off && contiguous {
        30
    } else {
        0
    };
    Some(score + placed.min(cap) - name.len() / 3)
}

/// Best score for `q` read with one typo at the start of the name or of a
/// word in it (after a space, underscore or hyphen), scored as if typed correctly minus
/// TYPO_COST, and never placed above a prefix.
fn typo_score(name: &Name, q: &[char]) -> Option<i32> {
    let off = leading_dot(&name.raw, q);
    let mut best = typo_at(name, off, q);
    for (i, _) in name.raw.iter().enumerate().filter(|(_, c)| word_break(**c)) {
        best = best.max(typo_at(name, i + 1, q));
    }
    best
}

fn typo_at(name: &Name, s: usize, q: &[char]) -> Option<i32> {
    let word = name.folded.get(s..)?;
    if word.first() != Some(&q[0]) {
        return None;
    }
    let fixed = word.get(..one_edit_prefix(word, q)?)?;
    Some(fuzzy_score(name, fixed, 30)? - TYPO_COST)
}

/// How long a prefix of `w` the query `q` spells with exactly one edit (a
/// wrong, extra, missing or swapped letter). Digits are never edited:
/// "hat_18" is another file than "hat_98", not a typo of it.
fn one_edit_prefix(w: &[char], q: &[char]) -> Option<usize> {
    let starts =
        |w: &[char], q: &[char]| w.len() >= q.len() && w.iter().zip(q).all(|(a, b)| a == b);
    // The first difference; none means `q` is a clean prefix, not a typo.
    let i = (0..q.len()).find(|&i| i >= w.len() || w[i] != q[i])?;
    if q[i].is_ascii_digit() || w.get(i).is_some_and(char::is_ascii_digit) {
        return None;
    }
    let rest = &q[i + 1..];
    let after = w.get(i + 1..).unwrap_or_default();
    if i + 1 < q.len()
        && i + 1 < w.len()
        && w[i] == q[i + 1]
        && w[i + 1] == q[i]
        && starts(&w[i + 2..], &q[i + 2..])
    {
        return Some(q.len());
    }
    if i < w.len() && starts(after, rest) {
        return Some(q.len());
    }
    if starts(&w[i..], rest) {
        return Some(q.len() - 1);
    }
    (i < w.len() && starts(after, &q[i..])).then_some(q.len() + 1)
}

fn find_slice(hay: &[char], needle: &[char]) -> Option<usize> {
    if needle.len() > hay.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn token_score(name: &Name, t: &Token) -> Option<i32> {
    let m = name.mask;
    let len = name.len();
    let folded = &name.folded;
    match t.mode {
        Mode::Fuzzy if takes_typos(&t.text, t.mode) => {
            if !t.fits(m) {
                return None;
            }
            let clean = if t.mask & !m == 0 {
                fuzzy_score(name, &t.text, 100)
            } else {
                None
            };
            clean.max(if m & t.start != 0 {
                typo_score(name, &t.text)
            } else {
                None
            })
        }
        Mode::Fuzzy => (t.mask & !m == 0)
            .then(|| fuzzy_score(name, &t.text, 100))
            .flatten(),
        Mode::Exact => {
            find_slice(folded, &t.text).map(|p| 40 + if p == 0 { 30 } else { 0 } - len / 3)
        }
        Mode::Prefix => folded.starts_with(&t.text).then(|| 60 - len / 3),
        Mode::Suffix => folded.ends_with(&t.text).then(|| 50 - len / 3),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_follows_the_type_filters_and_ignores_dotfiles() {
        for (name, expected) in [
            ("Holiday.JPG", Content::Media),
            ("song.flac", Content::Media),
            ("report.pdf", Content::Document),
            ("main.rs", Content::Code),
            ("backup.tar.gz", Content::Archive),
            ("windows.iso", Content::Archive),
            ("setup.exe", Content::Program),
            (".gitignore", Content::Other),
            ("README", Content::Other),
            ("font.ttf", Content::Other),
        ] {
            assert_eq!(content(name), expected, "{name}");
        }
    }

    fn score(name: &str, q: &str) -> Option<i32> {
        let query = Query::parse(q).unwrap();
        token_score(&named(name), &query.tokens[0])
    }

    /// A tree from `(parent, name, is_dir, logical)`, root first, parents
    /// before children, the way a scan delivers it.
    fn tree(entries: &[(Option<usize>, &str, bool, u64)]) -> Vec<ScanNode> {
        let mut nodes: Vec<ScanNode> = Vec::new();
        for (id, &(parent, name, is_dir, logical)) in entries.iter().enumerate() {
            if let Some(p) = parent {
                nodes[p].children.push(id);
            }
            nodes.push(ScanNode {
                id,
                parent,
                name: name.into(),
                is_dir,
                logical,
                allocated: logical,
                files: (!is_dir) as u64,
                children: vec![],
                note: String::new(),
                incomplete: false,
            });
        }
        nodes
    }

    fn names(nodes: &[ScanNode], q: &str, scope: usize) -> Vec<String> {
        let mut cache = NameMasks::default();
        let mut hits = Query::parse(q).unwrap().search(nodes, &mut cache, scope);
        hits.sort_by_key(|h| (std::cmp::Reverse(h.score), h.id));
        hits.into_iter().map(|h| nodes[h.id].name.clone()).collect()
    }

    fn fixture() -> Vec<ScanNode> {
        tree(&[
            (None, r"C:\scan", true, 0),
            (Some(0), "Projects", true, 0),
            (Some(1), "main.rs", false, 2_000),
            (Some(1), "domain.rs", false, 3_000),
            (Some(1), "Übersicht.pdf", false, 9 << 20),
            (Some(0), "Videos", true, 0),
            (Some(5), "holiday main cut.mp4", false, 3 << 30),
            (Some(5), "notes.txt", false, 10),
            (Some(0), "main.rs", false, 50),
        ])
    }

    #[test]
    fn whole_names_and_word_starts_outrank_scattered_letters() {
        let exact = score("main.rs", "main.rs").unwrap();
        let stem = score("main.rs", "main").unwrap();
        let inner = score("domain.rs", "main").unwrap();
        assert!(exact > stem && stem > inner, "{exact} {stem} {inner}");
        assert!(score("MyMainFile.rs", "mmf").unwrap() > score("mammoth_fuel.rs", "mmf").unwrap());
        assert_eq!(score("readme.md", "xyz"), None);
    }

    #[test]
    fn five_letter_words_forgive_one_typo_but_never_digits() {
        for typo in ["mian.rs", "mainn.rs", "man.rs", "maim.rs"] {
            assert!(score("main.rs", typo).is_some(), "{typo}");
        }
        let clean = score("manifest.json", "manif").unwrap();
        let typo = score("manifest.json", "mnaif").unwrap();
        assert!(clean > typo);
        assert_eq!(score("hat_18.png", "hat_98"), None);
        assert_eq!(score("main.rs", "mian"), None, "short words take no typos");
    }

    #[test]
    fn unicode_names_fold_case() {
        assert!(
            Query::parse(r"日本 é:\x").is_ok(),
            "multi-byte words must not split a char"
        );
        assert!(score("Übersicht.pdf", "übersicht").is_some());
        assert!(score("Übersicht.pdf", "UEB").is_none());
        assert!(score("Projects_日本語", "日本").is_some());
        assert!(score("ÉTÉ 2025.jpg", "été").is_some());
    }

    #[test]
    fn token_modes() {
        assert!(score("readme.md", "'adme").is_some());
        assert!(score("readme.md", "'rdme").is_none());
        assert!(score("readme.md", "^read").is_some());
        assert!(score("readme.md", "^adme").is_none());
        assert!(score("readme.md", ".md$").is_some());
        assert!(score("readme.md", "read$").is_none());
    }

    #[test]
    fn ranks_whole_tree_and_inherits_folder_words_below_scope() {
        let nodes = fixture();
        let found = names(&nodes, "main", 0);
        assert_eq!(found[..2], ["main.rs", "main.rs"]);
        assert!(found.contains(&"domain.rs".into()));
        assert!(found.contains(&"holiday main cut.mp4".into()));
        // "projects" is a folder word: only entries inside it match both.
        assert_eq!(names(&nodes, "projects main", 0), ["main.rs", "domain.rs"]);
        // The scope's own name is not part of the query.
        assert_eq!(names(&nodes, "projects main", 1), Vec::<String>::new());
        assert_eq!(names(&nodes, "main", 1), ["main.rs", "domain.rs"]);
    }

    #[test]
    fn exclusions_prune_folders_and_filters_select_attributes() {
        let nodes = fixture();
        assert_eq!(
            names(&nodes, "main !projects", 0),
            ["main.rs", "holiday main cut.mp4"]
        );
        assert_eq!(names(&nodes, "ext:mp4", 0), ["holiday main cut.mp4"]);
        assert_eq!(names(&nodes, "type:doc", 0), ["Übersicht.pdf", "notes.txt"]);
        assert_eq!(names(&nodes, "size:>1gib", 0), ["holiday main cut.mp4"]);
        assert_eq!(names(&nodes, "size:1k..5kb", 0), ["main.rs", "domain.rs"]);
        assert_eq!(names(&nodes, "kind:dir", 0), ["Projects", "Videos"]);
        assert_eq!(
            names(&nodes, r"path:\videos\ kind:file", 0),
            ["holiday main cut.mp4", "notes.txt"]
        );
        assert_eq!(
            names(&nodes, r"path:\videos\ kind:file", 0),
            names(&nodes, "path:/VIDEOS/ kind:file", 0)
        );
        assert_eq!(names(&nodes, r"C:\scan\Projects\main", 0), ["main.rs"]);
        assert_eq!(names(&nodes, r"C:\scan\Projects\ ^d", 0), ["domain.rs"]);
    }

    #[test]
    fn quoted_words_and_query_errors() {
        let nodes = fixture();
        assert_eq!(names(&nodes, "\"main cut\"", 0), ["holiday main cut.mp4"]);
        for bad in ["size:>abc", "size:5..1", "kind:blob", "type:nope", "ext:"] {
            assert_eq!(
                Query::parse(bad).unwrap_err(),
                format!("Invalid search filter: {bad}")
            );
        }
        assert!(Query::parse("   ").unwrap().is_empty());
        assert!(!Query::parse("unknown:value").unwrap().is_empty());
        assert!(
            Query::parse("path:").is_err(),
            "an empty filter is an error, not text"
        );
        assert!(
            Query::parse("a b c d e f g h zzz").is_err(),
            "no word is dropped silently"
        );
    }

    #[test]
    fn repeated_filters_narrow_and_phrases_stay_contiguous() {
        let nodes = fixture();
        assert_eq!(
            names(&nodes, "size:>1k size:<5k", 0),
            ["main.rs", "domain.rs"]
        );
        assert!(names(&nodes, "kind:file kind:dir", 0).is_empty());
        assert_eq!(names(&nodes, "size:1,5k..5kb", 0), ["main.rs", "domain.rs"]);
        for ambiguous in ["size:>1,000", "size:1,000,000"] {
            assert!(Query::parse(ambiguous).is_err(), "{ambiguous}");
        }
        let nodes = tree(&[
            (None, r"C:\scan", true, 0),
            (Some(0), "holiday main cut.mp4", false, 1),
            (Some(0), "domain recut.mp4", false, 1),
        ]);
        assert_eq!(
            names(&nodes, "\"main cut\"", 0),
            ["holiday main cut.mp4"],
            "a quoted phrase does not match scattered letters"
        );
    }

    #[test]
    fn extension_lists_offer_alternatives_but_separate_filters_intersect() {
        let nodes = fixture();
        for query in [
            "type:doc ext:pdf",
            "ext:.PDF type:doc",
            "ext:jpg,pdf ext:txt,pdf",
        ] {
            assert_eq!(names(&nodes, query, 0), ["Übersicht.pdf"], "{query}");
        }
        for query in [
            "ext:rs ext:txt",
            "type:image type:doc",
            "type:audio ext:mp4 ext:pdf",
        ] {
            assert!(names(&nodes, query, 0).is_empty(), "{query}");
        }
        assert_eq!(
            names(&nodes, "type:doc,video ext:mp4,txt", 0),
            ["holiday main cut.mp4", "notes.txt"]
        );
        let nodes = tree(&[
            (None, "root", true, 0),
            (Some(0), ".jpg", false, 1),
            (Some(0), ".photo.JPG", false, 1),
            (Some(0), "test.ÉTÉ", false, 1),
        ]);
        assert_eq!(names(&nodes, "type:image", 0), [".photo.JPG"]);
        assert_eq!(names(&nodes, "ext:été", 0), ["test.ÉTÉ"]);
    }

    #[test]
    fn single_word_and_attribute_shortcuts_preserve_ranking_and_scope() {
        let nodes = fixture();
        let mut masks = NameMasks::default();
        for filter in [
            "main",
            "main ext:rs",
            "^Pro",
            "übersciht",
            ".rs$",
            "kind:file",
            "size:>0",
            "",
        ] {
            let mut run = |s: &str| Query::parse(s).unwrap().search(&nodes, &mut masks, 0);
            // An exclusion requires the full tree walk. Nothing in this
            // fixture contains the excluded word.
            assert_eq!(run(filter), run(&format!("{filter} !absent")), "{filter}");
        }
        assert_eq!(
            names(&nodes, "!projects", 0),
            ["Videos", "holiday main cut.mp4", "notes.txt", "main.rs"]
        );
    }

    #[test]
    fn map_filters_cover_nested_results_exactly_once_and_respect_scope() {
        let nodes = tree(&[
            (None, "root", true, 120),
            (Some(0), "match", true, 100),
            (Some(1), "inner", true, 100),
            (Some(0), "elsewhere", true, 20),
            (Some(2), "match.txt", false, 100),
            (Some(3), "match.txt", false, 20),
        ]);
        let mut masks = NameMasks::default();
        let files = Query::parse("kind:file").unwrap();
        assert_eq!(files.map_entries(&nodes, &mut masks, 0), [4, 5]);
        assert_eq!(files.map_entries(&nodes, &mut masks, 1), [4]);
        assert!(masks.masks.is_empty(), "a kind filter needs no name index");
        let query = Query::parse("match").unwrap();
        assert_eq!(query.map_entries(&nodes, &mut masks, 0), [1, 5]);
        assert_eq!(query.map_entries(&nodes, &mut masks, 1), [4]);
    }

    #[test]
    fn byte_limits_keep_integer_precision_and_refuse_overflow() {
        assert_eq!(parse_size("9007199254740993"), Ok(9_007_199_254_740_993));
        assert_eq!(parse_size("18446744073709551615"), Ok(u64::MAX));
        assert_eq!(parse_size("18446744073709551616"), Err(()));
        assert_eq!(parse_size("16777216tib"), Err(()));
        assert_eq!(range(">18446744073709551615"), Err(()));
        assert_eq!(parse_size("0.49999999999999999999"), Ok(0));
        assert_eq!(parse_size("1.0005kb"), Ok(1001));
        assert_eq!(parse_size(".5m"), Ok(524288));
        for invalid in [".", "", "1..2", "1.2,3", "1.0.5g", "gb"] {
            assert!(parse_size(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn typos_are_forgiven_after_underscores_and_hyphens_too() {
        for name in ["2024 report.docx", "2024_report.docx", "2024-report.docx"] {
            assert!(score(name, "reprot").is_some(), "{name}");
        }
    }

    #[test]
    fn typing_a_dotfile_with_its_dot_still_ranks_it_first() {
        assert!(score(".gitignore", ".gitignore") > score("foo.gitignore", ".gitignore"));
        assert!(score(".gitignore", ".gitignore") >= score(".gitignore", "gitignore"));
    }

    #[cfg(not(windows))]
    #[test]
    fn a_pasted_unix_path_filters_by_path() {
        let nodes = tree(&[
            (None, "/scan", true, 0),
            (Some(0), "Projects", true, 0),
            (Some(1), "main.rs", false, 2_000),
            (Some(0), "main.rs", false, 50),
        ]);
        let hits = Query::parse("/scan/Projects/main").unwrap().search(
            &nodes,
            &mut NameMasks::default(),
            0,
        );
        assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn byte_mask_prefilter_agrees_with_folded_names() {
        for s in [
            ".gitignore",
            "a  b",
            "Main.RS",
            "holiday main cut.mp4",
            ".",
            " x",
            "a .b",
            "Z9-_@",
        ] {
            assert_eq!(ascii_mask(s), Some(named(s).mask), "{s:?}");
        }
        assert_eq!(ascii_mask("Übersicht"), None);
    }

    #[test]
    fn size_units_follow_their_prefix() {
        assert_eq!(range("5mib"), Ok((5 << 20, 5 << 20)));
        assert_eq!(range("5M"), Ok((5 << 20, 5 << 20)));
        assert_eq!(range("5mb"), Ok((5_000_000, 5_000_000)));
        assert_eq!(range("1.5k"), Ok((1536, 1536)));
        assert_eq!(range("0.1kb"), Ok((100, 100)));
        assert_eq!(range("<1kib"), Ok((0, 1023)));
        assert_eq!(range(">=2g"), Ok((2 << 30, u64::MAX)));
        assert_eq!(range("<0"), Err(()));
    }

    /// Search speed on a real scan, reported in docs/benchmarks.md. Export a
    /// scan, then run:
    /// `RIGOMETRY_BENCH_SCAN=scan.json cargo test --release bench_search -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a scan export; see docs/benchmarks.md"]
    fn bench_search_on_a_real_scan() {
        use std::time::{Duration, Instant};
        let Ok(path) = std::env::var("RIGOMETRY_BENCH_SCAN") else {
            eprintln!("RIGOMETRY_BENCH_SCAN is not set");
            return;
        };
        #[derive(serde::Deserialize)]
        struct Export {
            nodes: Vec<ScanNode>,
        }
        let file = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        let export: Export = serde_json::from_reader(file).unwrap();
        let nodes = std::sync::Arc::new(export.nodes);
        let started = Instant::now();
        let mut cache = NameMasks::default();
        cache.update(&nodes);
        println!(
            "{} entries; name masks built once in {:?}",
            nodes.len(),
            started.elapsed()
        );
        println!(
            "| Query | Results | p50 | p95 |
| --- | ---: | ---: | ---: |"
        );
        for q in [
            "docker",
            "gemma gguf",
            "reprot",
            "ext:mkv size:>1g",
            "kind:dir node_modules",
            r"path:\steamapps\ ext:pak",
            "readme !node_modules",
        ] {
            // As the UI does per keystroke: parse, search the tree, rank.
            let mut times: Vec<Duration> = Vec::new();
            let mut results = 0;
            for _ in 0..30 {
                let t = Instant::now();
                let query = Query::parse(q).unwrap();
                let mut hits = query.search(&nodes, &mut cache, 0);
                hits.sort_unstable_by_key(|h| std::cmp::Reverse(h.score));
                times.push(t.elapsed());
                results = hits.len();
            }
            times.sort_unstable();
            let ms = |d: Duration| d.as_secs_f64() * 1000.;
            println!(
                "| `{q}` | {results} | {:.0} ms | {:.0} ms |",
                ms(times[times.len() / 2]),
                ms(times[times.len() * 95 / 100])
            );
        }
    }
}
