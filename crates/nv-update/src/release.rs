//! A release as the GitHub Releases API describes it, and the pieces that matter here: the version
//! (from the tag), the notes, the page and the files. Nothing in it is signed, so nothing in it is
//! trusted: see [`crate::package`] for what binds a file to a version.

use serde::Deserialize;

use crate::error::{Error, ErrorKind, Result};
use crate::version::Version;

/// The checksum list in a release.
pub const SUMS_NAME: &str = "SHA256SUMS";
/// Its signature.
pub const SIG_NAME: &str = "SHA256SUMS.sig";

/// One file of a release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asset {
    /// File name.
    pub name: String,
    /// Where it is downloaded from.
    pub url: String,
    /// Size in bytes.
    pub size: u64,
}

/// A published release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    /// The version from the tag (`v26.12.1-alpha` gives `26.12.1-alpha`).
    pub version: Version,
    /// The release notes as written (Markdown); see [`plain_notes`].
    pub notes: String,
    /// Its files.
    pub assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

impl Release {
    fn from_api(r: ApiRelease) -> Option<Release> {
        Some(Release {
            version: Version::parse(&r.tag_name)?,
            notes: r.body.unwrap_or_default(),
            assets: r
                .assets
                .into_iter()
                .map(|a| Asset {
                    name: a.name,
                    url: a.browser_download_url,
                    size: a.size,
                })
                .collect(),
        })
    }

    /// The file called exactly `name`.
    pub fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.name == name)
    }

    /// One release object (`/releases/latest`).
    pub fn parse_latest(json: &[u8]) -> Result<Release> {
        let r: ApiRelease = serde_json::from_slice(json)
            .map_err(|e| Error::new(ErrorKind::BadResponse, format!("release: {e}")))?;
        let tag = r.tag_name.clone();
        Release::from_api(r).ok_or_else(|| {
            Error::new(
                ErrorKind::BadResponse,
                format!("the release tag `{tag}` is not a version"),
            )
        })
    }

    /// A list of releases (`/releases`): the highest version that is not a draft, pre-releases
    /// too.
    pub fn parse_list(json: &[u8]) -> Result<Release> {
        let list: Vec<ApiRelease> = serde_json::from_slice(json)
            .map_err(|e| Error::new(ErrorKind::BadResponse, format!("releases: {e}")))?;
        list.into_iter()
            .filter(|r| !r.draft)
            .filter_map(Release::from_api)
            .max_by(|a, b| a.version.cmp(&b.version))
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::NoRelease,
                    "the repository has no published release",
                )
            })
    }
}

/// Release notes as short plain text: Markdown headings, emphasis, code marks, images and HTML comments removed, links kept as their text,
/// list items as `• `, blank lines squeezed, at most `max_chars` characters (cut at a word, with `…`).
pub fn plain_notes(md: &str, max_chars: usize) -> String {
    let mut text = String::new();
    let mut in_comment = false;
    let mut blank = false;
    for raw in md.lines() {
        let mut line = raw.trim_end().to_owned();
        if in_comment {
            match line.find("-->") {
                Some(i) => {
                    line = line.get(i + 3..).unwrap_or("").to_owned();
                    in_comment = false;
                }
                None => continue,
            }
        }
        while let Some(i) = line.find("<!--") {
            match line.get(i..).and_then(|r| r.find("-->")) {
                Some(j) => line.replace_range(i..i + j + 3, ""),
                None => {
                    line.truncate(i);
                    in_comment = true;
                }
            }
        }
        let t = line.trim_start();
        if t.starts_with("```") {
            continue;
        }
        let t = t.trim_start_matches('#').trim_start();
        let t = if let Some(rest) = t
            .strip_prefix("- ")
            .or_else(|| t.strip_prefix("* "))
            .or_else(|| t.strip_prefix("+ "))
        {
            format!("• {rest}")
        } else {
            t.to_owned()
        };
        let t = strip_inline(&t);
        if t.trim().is_empty() {
            if !text.is_empty() {
                blank = true;
            }
            continue;
        }
        if blank {
            text.push('\n');
            blank = false;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(t.trim());
    }
    if text.chars().count() <= max_chars {
        return text;
    }
    let cut: String = text.chars().take(max_chars).collect();
    let cut = match cut.rfind([' ', '\n']) {
        Some(i) if i > max_chars / 2 => cut.get(..i).unwrap_or("").to_owned(),
        _ => cut,
    };
    format!("{}…", cut.trim_end())
}

/// `![alt](url)` → nothing, `[text](url)` → `text`, `**`, `__`, `*`, `_` (around words) and `` ` `` removed.
fn strip_inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        let image = c == '!' && chars.get(i + 1) == Some(&'[');
        if c == '[' || image {
            let start = if image { i + 2 } else { i + 1 };
            if let Some(close) = chars
                .iter()
                .skip(start)
                .position(|&x| x == ']')
                .map(|p| p + start)
                && chars.get(close + 1) == Some(&'(')
                && let Some(end) = chars
                    .iter()
                    .skip(close + 2)
                    .position(|&x| x == ')')
                    .map(|p| p + close + 2)
            {
                if !image {
                    out.extend(chars.get(start..close).unwrap_or_default());
                }
                i = end + 1;
                continue;
            }
        }
        match c {
            '`' => {}
            '*' | '_' => {
                let prev = i.checked_sub(1).and_then(|p| chars.get(p)).copied();
                let next = chars.get(i + 1).copied();
                let inside_word = prev.is_some_and(char::is_alphanumeric)
                    && next.is_some_and(char::is_alphanumeric);
                if inside_word {
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn api(tag: &str, pre: bool, draft: bool) -> Value {
        json!({"tag_name": tag, "body": "## New", "html_url": "https://example.org/r",
               "draft": draft, "prerelease": pre,
               "assets": [{"name": "SHA256SUMS", "browser_download_url": "https://example.org/s", "size": 1}]})
    }

    #[test]
    fn reads_latest_and_lists() {
        let r =
            Release::parse_latest(api("v26.12.1", false, false).to_string().as_bytes()).unwrap();
        assert_eq!(r.version.to_string(), "26.12.1");
        assert!(r.asset(SUMS_NAME).is_some() && r.asset(SIG_NAME).is_none());
        let list = json!([
            api("v26.12.1", false, false),
            api("v26.12.2-alpha", true, false),
            api("v99.0.0", false, true),
            api("nightly", false, false)
        ]);
        let newest = Release::parse_list(list.to_string().as_bytes()).unwrap();
        assert_eq!(newest.version.to_string(), "26.12.2-alpha");
        let kind = |r: Result<Release>| r.unwrap_err().kind;
        assert_eq!(kind(Release::parse_list(b"[]")), ErrorKind::NoRelease);
        assert_eq!(kind(Release::parse_list(b"<html>")), ErrorKind::BadResponse);
        assert_eq!(kind(Release::parse_latest(b"{}")), ErrorKind::BadResponse);
    }

    #[test]
    fn notes_become_short_plain_text() {
        let md = "# Example X 1.2\n\n<!-- internal -->Intro with [a link](https://x.org) and `code`.\n\n\n* one_two\n* __two__\n\n```\nlet x = 1;\n```\n![logo](l.png)\n";
        assert_eq!(
            plain_notes(md, 1000),
            "Example X 1.2\n\nIntro with a link and code.\n\n• one_two\n• two\n\nlet x = 1;"
        );
        let long = "word ".repeat(100);
        let short = plain_notes(&long, 40);
        assert!(
            short.ends_with('…') && short.chars().count() <= 41,
            "{short}"
        );
        assert_eq!(plain_notes("<!-- a\nb -->\nText", 100), "Text");
    }
}
