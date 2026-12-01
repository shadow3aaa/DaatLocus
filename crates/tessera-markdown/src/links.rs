use std::collections::{HashMap, HashSet};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use url::{ParseError, Url};

/// Explicit HTTP(S) document URL used to resolve relative links for the host.
/// The renderer never loads this URL.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LinkBase(Url);

impl LinkBase {
    /// Return a base only for an absolute HTTP(S) URL with a host.
    pub fn parse(value: &str) -> Option<Self> {
        let url = Url::parse(value).ok()?;
        (!value.chars().any(char::is_control) && is_web(&url)).then_some(Self(url))
    }
}

fn is_web(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && url.has_host()
}

pub(crate) fn destination(value: &str, base: Option<&LinkBase>) -> Option<String> {
    if value.is_empty()
        || value.trim() != value
        || value.starts_with('#')
        || value.chars().any(char::is_control)
        || value.contains('\\')
    {
        return None;
    }
    match Url::parse(value) {
        Ok(url)
            if is_web(&url)
                && value
                    .split_once(':')
                    .is_some_and(|(_, rest)| rest.starts_with("//")) =>
        {
            Some(value.to_owned())
        }
        Err(ParseError::RelativeUrlWithoutBase) if !value.starts_with("//") => {
            let base = &base?.0;
            let resolved = base.join(value).ok()?;
            (resolved.origin() == base.origin()).then(|| resolved.into())
        }
        _ => None,
    }
}

/// Format a recipient already recognized by the CommonMark email-autolink grammar.
pub(crate) fn email_autolink(recipient: &str) -> String {
    // Encode URI delimiters and literal percent signs in the mailbox. A
    // recipient must not turn into a query, fragment, or percent escape.
    const RECIPIENT: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~')
        .remove(b'@')
        .remove(b'+');
    format!("mailto:{}", utf8_percent_encode(recipient, RECIPIENT))
}

pub(crate) fn fragment(value: &str) -> Option<String> {
    let id = percent_encoding::percent_decode_str(value.strip_prefix('#')?)
        .decode_utf8()
        .ok()?;
    (!id.chars().any(char::is_control)).then(|| id.into_owned())
}

#[derive(Default)]
pub(crate) struct HeadingIds {
    pub used: HashSet<String>,
    next_suffix: HashMap<String, usize>,
}

impl HeadingIds {
    pub fn generate(&mut self, heading: impl Iterator<Item = char>) -> Option<String> {
        let mut slug = String::new();
        let mut space = false;
        for c in heading.flat_map(char::to_lowercase) {
            if c.is_alphanumeric() || matches!(c, '-' | '_') {
                if space && !slug.is_empty() {
                    slug.push('-');
                }
                slug.push(c);
                space = false;
            } else if c.is_whitespace() {
                space = true;
            }
        }
        let slug = slug.trim_matches('-');
        if slug.is_empty() {
            return None;
        }
        if self.used.insert(slug.to_owned()) {
            return Some(slug.to_owned());
        }
        let suffix = self.next_suffix.entry(slug.to_owned()).or_insert(1);
        loop {
            let id = format!("{slug}-{suffix}");
            *suffix += 1;
            if self.used.insert(id.clone()) {
                return Some(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_an_explicit_base_and_blocks_non_web_schemes_and_authority_references() {
        let base = LinkBase::parse("https://docs.invalid/guide/page.md").unwrap();
        assert_eq!(
            destination("../report?q=full#summary", Some(&base)).as_deref(),
            Some("https://docs.invalid/report?q=full#summary")
        );
        assert!(destination("../report", None).is_none());
        for target in [
            "//other.invalid/",
            "//docs.invalid/",
            "/\\other.invalid/",
            "file:///paths",
            "https:other.invalid",
            "javascript:void(0)",
            "#anchor",
            "",
            " mailto:x@y.test",
        ] {
            assert_eq!(destination(target, Some(&base)), None, "{target:?}");
        }
        assert_eq!(fragment("#%E7%AB%A0").as_deref(), Some("章"));
        assert_eq!(fragment("#%FF"), None);
    }
}
