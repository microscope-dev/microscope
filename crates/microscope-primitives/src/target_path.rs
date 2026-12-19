//! Host-independent target path parser (`/` and `\`, POSIX and Windows drive/UNC roots).
//!
//! Debug info, symbol tables, and captures may originate on an OS whose path
//! syntax differs from the host inspecting them (e.g. a Windows `C:\...` or
//! `\\server\share\...` path inspected on macOS or Linux). `TargetPath` parses
//! UTF-8 target paths without allocation or host `std::path::Path` bias.

use std::fmt;

#[inline]
const fn is_sep(b: u8) -> bool {
    b == b'/' || b == b'\\'
}

/// Root prefix of a [`TargetPath`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetRoot<'a> {
    /// Leading `/` or single `\`.
    Posix,
    /// Windows drive prefix (`C:\` / `C:/` when `rooted == true`, `C:rel` when `false`).
    /// The drive letter is normalized to ASCII uppercase.
    WindowsDrive { letter: u8, rooted: bool },
    /// UNC share root (`\\server\share` or `//server/share` when using backslashes).
    Unc { server: &'a str, share: &'a str },
}

/// Logical component of a [`TargetPath`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetComponent<'a> {
    Root(TargetRoot<'a>),
    CurDir,
    ParentDir,
    Normal(&'a str),
}

/// Borrowed, host-OS-neutral view of a target path string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TargetPath<'a>(&'a str);

impl<'a> TargetPath<'a> {
    #[must_use]
    pub const fn new(raw: &'a str) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn as_str(self) -> &'a str {
        self.0
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0.is_empty()
    }

    /// Splits `(optional_root, remaining_relative_slice)`.
    #[must_use]
    pub fn split_root(self) -> (Option<TargetRoot<'a>>, &'a str) {
        let s = self.0;
        let bytes = s.as_bytes();

        // Windows UNC path: `\\server\share...` (require backslashes so POSIX `//foo`
        // stays a POSIX rooted path rather than eating `foo` as a UNC server).
        if bytes.len() >= 2
            && bytes.first() == Some(&b'\\')
            && bytes.get(1) == Some(&b'\\')
            && let Some(after_slashes) = s.get(2..)
        {
            // Strip `\\?\` or `\\.\` verbatim/device prefixes before drive or UNC.
            if let Some(rest) = after_slashes
                .strip_prefix("?\\")
                .or_else(|| after_slashes.strip_prefix(".\\"))
            {
                if let Some(unc_rest) = rest
                    .strip_prefix("UNC\\")
                    .or_else(|| rest.strip_prefix("unc\\"))
                    && let Some((root, tail)) = parse_unc_server_share(unc_rest)
                {
                    return (Some(root), tail);
                }
                return Self(rest).split_root();
            }
            if let Some((root, tail)) = parse_unc_server_share(after_slashes) {
                return (Some(root), tail);
            }
        }

        // Windows drive letter: `C:\...`, `C:/...`, or `C:rel`.
        if let [first, b':', ..] = bytes
            && first.is_ascii_alphabetic()
        {
            let letter = first.to_ascii_uppercase();
            let after_colon = s.get(2..).unwrap_or_default();
            let rooted = after_colon.as_bytes().first().copied().is_some_and(is_sep);
            let tail = trim_leading_seps(after_colon);
            return (Some(TargetRoot::WindowsDrive { letter, rooted }), tail);
        }

        // POSIX or single-backslash root.
        if bytes.first().copied().is_some_and(is_sep) {
            return (Some(TargetRoot::Posix), trim_leading_seps(s));
        }

        (None, s)
    }

    #[must_use]
    pub fn is_absolute(self) -> bool {
        matches!(
            self.split_root().0,
            Some(
                TargetRoot::Posix
                    | TargetRoot::Unc { .. }
                    | TargetRoot::WindowsDrive { rooted: true, .. }
            )
        )
    }

    /// Iterates all components (root, `.`, `..`, and normal segments) without collapsing `..`.
    #[must_use]
    pub fn components(self) -> Components<'a> {
        let (root, rest) = self.split_root();
        Components { root, rest }
    }

    /// Iterates only [`TargetComponent::Normal`] segments.
    pub fn normal_components(self) -> impl Iterator<Item = &'a str> {
        self.components().filter_map(|c| match c {
            TargetComponent::Normal(seg) => Some(seg),
            _ => None,
        })
    }

    /// Returns the final path segment (basename), or `None` if the path ends at a root or `..`.
    #[must_use]
    pub fn file_name(self) -> Option<&'a str> {
        let (_, mut rest) = self.split_root();
        rest = trim_trailing_seps(rest);
        if rest.is_empty() {
            return None;
        }
        let last = match rest.rfind(['/', '\\']) {
            Some(idx) => rest.get(idx + 1..).unwrap_or_default(),
            None => rest,
        };
        match last {
            "" | "." | ".." => None,
            name => Some(name),
        }
    }

    /// Returns the final non-empty segment, falling back to the raw string when empty/root.
    #[must_use]
    pub fn basename_or_raw(self) -> &'a str {
        self.file_name().unwrap_or(self.0)
    }

    /// Returns the file extension (without the leading `.`) of [`Self::file_name`].
    #[must_use]
    pub fn extension(self) -> Option<&'a str> {
        let name = self.file_name()?;
        let dot = name.rfind('.')?;
        if dot == 0 {
            return None;
        }
        name.get(dot + 1..)
    }

    /// Returns the parent directory slice, preserving original separators.
    #[must_use]
    pub fn parent(self) -> Option<Self> {
        let (root, rest) = self.split_root();
        let trimmed_rest = trim_trailing_seps(rest);
        if trimmed_rest.is_empty() {
            return None;
        }
        let trimmed_total_len = self.0.len() - (rest.len() - trimmed_rest.len());
        let trimmed_full = self.0.get(..trimmed_total_len)?;
        let root_prefix_len = trimmed_full.len() - trimmed_rest.len();

        match trimmed_rest.rfind(['/', '\\']) {
            Some(rel_sep) => {
                let head_rel = trim_trailing_seps(trimmed_rest.get(..rel_sep)?);
                let end = root_prefix_len + head_rel.len();
                Some(Self(self.0.get(..end)?))
            }
            None => {
                if root.is_some() {
                    Some(Self(self.0.get(..root_prefix_len)?))
                } else {
                    Some(Self(""))
                }
            }
        }
    }

    /// Strips whole leading components matching `prefix` across `/` and `\` separators
    /// (without collapsing `..`, matching `std::path::Path::strip_prefix` semantics).
    #[must_use]
    pub fn strip_prefix(self, prefix: Self) -> Option<Self> {
        let (self_root, self_rest) = self.split_root();
        let (pref_root, pref_rest) = prefix.split_root();
        if !roots_match(self_root, pref_root) {
            return None;
        }

        let mut cur = self_rest;
        for pref_seg in raw_segments(pref_rest) {
            cur = trim_leading_seps(cur);
            let (seg, after) = next_raw_segment(cur)?;
            if !segments_equal(self_root, seg, pref_seg) {
                return None;
            }
            cur = after;
        }
        Some(Self(trim_leading_seps(cur)))
    }
}

impl fmt::Display for TargetPath<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

fn trim_leading_seps(mut s: &str) -> &str {
    while let Some(&first) = s.as_bytes().first() {
        if !is_sep(first) {
            break;
        }
        s = s.get(1..).unwrap_or_default();
    }
    s
}

fn trim_trailing_seps(mut s: &str) -> &str {
    while let Some(&last) = s.as_bytes().last() {
        if !is_sep(last) {
            break;
        }
        s = s.get(..s.len() - 1).unwrap_or_default();
    }
    s
}

fn next_raw_segment(s: &str) -> Option<(&str, &str)> {
    let s = trim_leading_seps(s);
    if s.is_empty() {
        return None;
    }
    match s.find(['/', '\\']) {
        Some(idx) => Some((
            s.get(..idx).unwrap_or_default(),
            s.get(idx + 1..).unwrap_or_default(),
        )),
        None => Some((s, "")),
    }
}

fn raw_segments(mut s: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        let (seg, rest) = next_raw_segment(s)?;
        s = rest;
        Some(seg)
    })
}

fn parse_unc_server_share(after_slashes: &str) -> Option<(TargetRoot<'_>, &str)> {
    let sep1 = after_slashes.find(['/', '\\'])?;
    let server = after_slashes.get(..sep1)?;
    if server.is_empty() {
        return None;
    }
    let after_server = trim_leading_seps(after_slashes.get(sep1 + 1..)?);
    if after_server.is_empty() {
        return None;
    }
    let (share, tail) = match after_server.find(['/', '\\']) {
        Some(sep2) => (
            after_server.get(..sep2)?,
            trim_leading_seps(after_server.get(sep2 + 1..)?),
        ),
        None => (after_server, ""),
    };
    if share.is_empty() {
        return None;
    }
    Some((TargetRoot::Unc { server, share }, tail))
}

fn roots_match(a: Option<TargetRoot<'_>>, b: Option<TargetRoot<'_>>) -> bool {
    match (a, b) {
        (None, None) | (Some(TargetRoot::Posix), Some(TargetRoot::Posix)) => true,
        (
            Some(TargetRoot::WindowsDrive {
                letter: la,
                rooted: ra,
            }),
            Some(TargetRoot::WindowsDrive {
                letter: lb,
                rooted: rb,
            }),
        ) => la == lb && ra == rb,
        (
            Some(TargetRoot::Unc {
                server: sa,
                share: sha,
            }),
            Some(TargetRoot::Unc {
                server: sb,
                share: shb,
            }),
        ) => sa.eq_ignore_ascii_case(sb) && sha.eq_ignore_ascii_case(shb),
        _ => false,
    }
}

const fn is_windows_root(root: Option<TargetRoot<'_>>) -> bool {
    matches!(
        root,
        Some(TargetRoot::WindowsDrive { .. } | TargetRoot::Unc { .. })
    )
}

fn segments_equal(root: Option<TargetRoot<'_>>, a: &str, b: &str) -> bool {
    if is_windows_root(root) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Iterator over [`TargetComponent`]s of a [`TargetPath`].
pub struct Components<'a> {
    root: Option<TargetRoot<'a>>,
    rest: &'a str,
}

impl<'a> Iterator for Components<'a> {
    type Item = TargetComponent<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(root) = self.root.take() {
            return Some(TargetComponent::Root(root));
        }
        let (seg, after) = next_raw_segment(self.rest)?;
        self.rest = after;
        Some(match seg {
            "." => TargetComponent::CurDir,
            ".." => TargetComponent::ParentDir,
            other => TargetComponent::Normal(other),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_posix_windows_drive_and_unc_paths_identically_on_any_host() {
        let win = TargetPath::new(r"C:\Users\alice\project\src\main.rs");
        assert!(win.is_absolute());
        assert_eq!(win.file_name(), Some("main.rs"));
        assert_eq!(win.extension(), Some("rs"));
        assert_eq!(
            win.parent().map(TargetPath::as_str),
            Some(r"C:\Users\alice\project\src")
        );
        assert_eq!(
            win.normal_components().collect::<Vec<_>>(),
            ["Users", "alice", "project", "src", "main.rs"]
        );
        assert_eq!(
            win.strip_prefix(TargetPath::new("c:/users/alice/project"))
                .map(TargetPath::as_str),
            Some(r"src\main.rs")
        );

        let verbatim = TargetPath::new(r"\\?\D:\build\out\app.exe");
        assert!(verbatim.is_absolute());
        assert_eq!(verbatim.file_name(), Some("app.exe"));
        assert_eq!(verbatim.extension(), Some("exe"));

        let unc = TargetPath::new(r"\\fileserver\builds\app\lib.dll");
        assert!(unc.is_absolute());
        assert_eq!(
            unc.split_root().0,
            Some(TargetRoot::Unc {
                server: "fileserver",
                share: "builds",
            })
        );
        assert_eq!(unc.file_name(), Some("lib.dll"));
        assert_eq!(
            unc.strip_prefix(TargetPath::new(r"\\FILESERVER\Builds\app"))
                .map(TargetPath::as_str),
            Some("lib.dll")
        );

        let posix = TargetPath::new("/home/dev/work/../src/lib.rs");
        assert!(posix.is_absolute());
        assert_eq!(posix.file_name(), Some("lib.rs"));
        assert_eq!(
            posix
                .strip_prefix(TargetPath::new("/home/dev"))
                .map(TargetPath::as_str),
            Some("work/../src/lib.rs")
        );
        // Must not collapse `..` when matching prefixes.
        assert_eq!(posix.strip_prefix(TargetPath::new("/home/dev/src")), None);
    }
}
