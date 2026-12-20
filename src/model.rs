use anyhow::{Context as _, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use unicode_normalization::UnicodeNormalization as _;

pub type WorkingFiles = BTreeMap<String, Option<Snapshot>>;

pub const MANIFEST: &str = ".overgit/manifest.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub mode: String,
    #[serde(with = "bytes")]
    pub data: Vec<u8>,
}

mod bytes {
    use super::*;
    pub fn serialize<S: Serializer>(data: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(data))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(String::deserialize(de)?)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Add,
    Override,
    Replace,
    Delete,
}
impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Override => "override",
            Self::Replace => "replace",
            Self::Delete => "delete",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub kind: Kind,
    pub base: Option<Snapshot>,
}

impl Entry {
    pub fn owned(base: Option<Snapshot>) -> Self {
        Self {
            kind: if base.is_some() {
                Kind::Override
            } else {
                Kind::Add
            },
            base,
        }
    }

    pub fn replace() -> Self {
        Self {
            kind: Kind::Replace,
            base: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: u32,
    #[serde(deserialize_with = "unique_entries")]
    pub entries: BTreeMap<String, Entry>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub opaque: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub patterns: BTreeSet<String>,
}
fn unique_entries<'de, D: Deserializer<'de>>(de: D) -> Result<BTreeMap<String, Entry>, D::Error> {
    struct Owners;
    impl<'de> serde::de::Visitor<'de> for Owners {
        type Value = BTreeMap<String, Entry>;

        fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            out.write_str("one ownership entry per path")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut owners = BTreeMap::new();
            while let Some(path) = map.next_key::<String>()? {
                if owners.contains_key(&path) {
                    return Err(serde::de::Error::custom(format!(
                        "duplicate manifest path {path:?}"
                    )));
                }
                owners.insert(path, map.next_value()?);
            }
            Ok(owners)
        }
    }
    de.deserialize_map(Owners)
}
impl Default for Manifest {
    fn default() -> Self {
        Self {
            version: 2,
            entries: BTreeMap::new(),
            opaque: BTreeSet::new(),
            patterns: BTreeSet::new(),
        }
    }
}
impl Manifest {
    pub fn parse(data: &[u8]) -> Result<Self> {
        let manifest: Self = serde_json::from_slice(data)?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn opaque_directory(&self, path: &str) -> Option<&str> {
        self.opaque.get(path).map(String::as_str).or_else(|| {
            parents(path).find_map(|parent| self.opaque.get(parent).map(String::as_str))
        })
    }

    pub fn matching_pattern(&self, path: &str) -> Option<&str> {
        self.patterns
            .iter()
            .find(|pattern| matches_pattern(pattern, path))
            .map(String::as_str)
    }

    pub fn has_masks(&self) -> bool {
        !self.opaque.is_empty() || !self.patterns.is_empty()
    }

    pub fn is_masked(&self, path: &str) -> bool {
        self.opaque_directory(path).is_some() || self.matching_pattern(path).is_some()
    }

    /// Called for tracked paths. Untracked files only belong to the overlay after add.
    pub fn manages_tracked(&self, path: &str) -> bool {
        self.entries.contains_key(path) || self.is_masked(path)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 2,
            "unsupported manifest version {}; expected 2",
            self.version
        );
        for pattern in &self.patterns {
            validate_pattern(pattern)?;
        }
        let mut folded = BTreeSet::new();
        for (path, entry) in &self.entries {
            validate_path(path)?;
            ensure!(
                folded.insert(path_identity(path)),
                "canonically or case-colliding manifest path {path:?}"
            );
            ensure!(
                matches!(entry.kind, Kind::Add | Kind::Replace) == entry.base.is_none(),
                "invalid fork snapshot for {path:?}"
            );
            if let Some(base) = &entry.base {
                base.validate()?;
            }
            if entry.kind == Kind::Delete
                && let Some(pattern) = self.matching_pattern(path)
            {
                bail!("redundant whiteout {path:?} matches pattern {pattern:?}");
            }
        }
        let mut directories = BTreeMap::new();
        for dir in &self.opaque {
            validate_path(dir)?;
            let identity = path_identity(dir);
            ensure!(
                !folded.contains(&identity) && directories.insert(identity, dir).is_none(),
                "colliding opaque directory {dir:?}"
            );
        }
        for path in self.entries.keys().chain(&self.opaque) {
            for parent in parents(path) {
                let identity = path_identity(parent);
                ensure!(
                    !folded.contains(&identity),
                    "overlapping manifest paths {path:?} and {parent:?}"
                );
                if let Some(dir) = directories.get(&identity) {
                    ensure!(
                        *dir == parent,
                        "ambiguous opaque directory spelling at {path:?}; use {dir:?}"
                    );
                    ensure!(
                        self.entries
                            .get(path)
                            .is_some_and(|e| e.kind != Kind::Delete),
                        "redundant whiteout or opaque directory {path:?} inside {dir:?}"
                    );
                }
            }
        }
        Ok(())
    }
}

pub fn parents(path: &str) -> impl DoubleEndedIterator<Item = &str> {
    path.match_indices('/').map(|(end, _)| &path[..end])
}
impl Snapshot {
    pub fn manifest(&self, label: &str) -> Result<Manifest> {
        ensure!(self.mode == "100644", "{label} must be a regular file");
        Manifest::parse(&self.data)
    }
    pub fn regular(data: Vec<u8>) -> Self {
        Self {
            mode: "100644".into(),
            data,
        }
    }

    pub fn file_type(&self) -> &'static str {
        if self.mode == "120000" {
            "symlink"
        } else {
            "file"
        }
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            matches!(self.mode.as_str(), "100644" | "100755" | "120000"),
            "unsupported file mode {}",
            self.mode
        );
        if self.mode == "120000" {
            ensure!(
                !self.data.is_empty() && !self.data.contains(&0),
                "invalid symlink target"
            );
        }
        Ok(())
    }
}
pub fn reserved(component: &str, at_root: bool) -> bool {
    component.eq_ignore_ascii_case(".git")
        || (at_root && component.eq_ignore_ascii_case(".overgit"))
}
pub fn validate_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty() && !path.contains('\0'),
        "invalid empty or NUL path"
    );
    for (index, part) in path.split('/').enumerate() {
        ensure!(!matches!(part, "" | "." | ".."), "invalid path {path:?}");
        ensure!(!reserved(part, index == 0), "reserved path {path:?}");
    }
    Ok(())
}

/// Portable ownership identity, without changing the stored path spelling.
pub fn path_identity(path: &str) -> String {
    if path.is_ascii() {
        return path.to_ascii_lowercase();
    }
    path.nfc().flat_map(char::to_lowercase).nfc().collect()
}

// A star spans characters inside a segment. A whole `**` spans path components.
enum Atom {
    Char(char),
    Any,
    Star,
    Class(bool, Vec<(char, char)>),
}
impl Atom {
    fn accepts(&self, ch: char) -> bool {
        match self {
            Self::Char(literal) => *literal == ch,
            Self::Any => true,
            Self::Star => false,
            Self::Class(negated, ranges) => {
                *negated != ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&ch))
            }
        }
    }
}
type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;
fn unescape(ch: char, chars: &mut Chars<'_>) -> Result<char> {
    if ch == '\\' {
        chars.next().context("trailing escape in pattern")
    } else {
        Ok(ch)
    }
}
fn class_char(chars: &mut Chars<'_>) -> Result<char> {
    let ch = chars
        .next()
        .context("unclosed character class in pattern")?;
    unescape(ch, chars)
}
fn character_class(chars: &mut Chars<'_>) -> Result<Atom> {
    let negated = chars.next_if(|c| matches!(c, '!' | '^')).is_some();
    let mut ranges = Vec::new();
    loop {
        let lo = class_char(chars)?;
        let hi = if chars.next_if_eq(&'-').is_none() {
            lo
        } else if chars.peek() == Some(&']') {
            ranges.push(('-', '-'));
            lo
        } else {
            class_char(chars)?
        };
        ensure!(lo <= hi, "reversed range {lo:?}-{hi:?} in pattern");
        ranges.push((lo, hi));
        if chars.next_if_eq(&']').is_some() {
            return Ok(Atom::Class(negated, ranges));
        }
    }
}
fn segment_atoms(segment: &str) -> Result<Vec<Atom>> {
    let mut chars = segment.chars().peekable();
    let mut atoms = Vec::new();
    while let Some(ch) = chars.next() {
        atoms.push(match ch {
            '*' => {
                while chars.next_if_eq(&'*').is_some() {}
                Atom::Star
            }
            '?' => Atom::Any,
            '[' => character_class(&mut chars)?,
            ch => Atom::Char(unescape(ch, &mut chars)?),
        });
    }
    Ok(atoms)
}
/// A mismatch after a star retries the remaining rules one item further on.
/// A trailing `**` needs a descendant, while a character `*` may be empty.
fn wildcard<P, T>(
    rules: &[P],
    items: &[T],
    is_star: impl Fn(&P) -> bool,
    accepts: impl Fn(&P, &T) -> bool,
    require_descendant: bool,
) -> bool {
    let (mut rule, mut position, mut last_star, mut star_end) = (0, 0, None, 0);
    while position < items.len() {
        if let Some(p) = rules.get(rule)
            && is_star(p)
        {
            if require_descendant && rule + 1 == rules.len() {
                return true;
            }
            (last_star, star_end, rule) = (Some(rule), position, rule + 1);
        } else if let Some(p) = rules.get(rule)
            && accepts(p, &items[position])
        {
            (rule, position) = (rule + 1, position + 1);
        } else if let Some(back) = last_star {
            star_end += 1;
            (position, rule) = (star_end, back + 1);
        } else {
            return false;
        }
    }
    while rules.get(rule).is_some_and(&is_star) && (!require_descendant || rule + 1 < rules.len()) {
        rule += 1;
    }
    rule == rules.len()
}

fn match_segment(rule: &str, text: &str) -> bool {
    if !rule.contains(['*', '?', '[', '\\']) {
        return rule == text;
    }
    segment_atoms(rule).is_ok_and(|atoms| {
        wildcard(
            &atoms,
            &text.chars().collect::<Vec<_>>(),
            |atom| matches!(atom, Atom::Star),
            |atom, &ch| atom.accepts(ch),
            false,
        )
    })
}
fn segments(pattern: &str) -> impl Iterator<Item = &str> {
    pattern.strip_prefix('/').unwrap_or(pattern).split('/')
}
pub fn matches_pattern(pattern: &str, path: &str) -> bool {
    if !pattern.contains('/') {
        return match_segment(pattern, path.rsplit('/').next().unwrap_or(path));
    }
    let rules: Vec<_> = segments(pattern).collect();
    let parts: Vec<_> = path.split('/').collect();
    wildcard(
        &rules,
        &parts,
        |rule| *rule == "**",
        |rule, text| match_segment(rule, text),
        true,
    )
}
pub fn validate_pattern(pattern: &str) -> Result<()> {
    ensure!(
        !pattern.is_empty() && !pattern.contains(['\0', '\n', '\r']),
        "invalid empty or control-character pattern {pattern:?}"
    );
    ensure!(
        !pattern.starts_with('!'),
        "negation patterns are unsupported at {pattern:?}; use `overgit add` to keep a specific file"
    );
    ensure!(
        !pattern.ends_with('/'),
        "trailing '/' is unsupported in pattern {pattern:?}; use `overgit rm <dir>` or `/**`"
    );
    for (index, segment) in segments(pattern).enumerate() {
        ensure!(
            !segment.is_empty(),
            "invalid path segment in pattern {pattern:?}"
        );
        let literal: Option<String> = segment_atoms(segment)?
            .into_iter()
            .map(|atom| match atom {
                Atom::Char(ch) => Some(ch),
                _ => None,
            })
            .collect();
        if let Some(literal) = literal {
            ensure!(
                !matches!(literal.as_str(), "." | ".."),
                "invalid path segment in pattern {pattern:?}"
            );
            ensure!(
                !reserved(&literal, index == 0),
                "reserved pattern {pattern:?}"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/models/wildcard.rs"]
mod wildcard_tests;
