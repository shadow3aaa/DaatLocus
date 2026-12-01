//! Local, color-only highlighting of fenced code. No language code is run.

use std::{ops::Range, sync::OnceLock};

use syntect::{
    easy::ScopeRangeIterator,
    parsing::{ParseState, Scope, ScopeStack, SyntaxSet},
};

const MAX_BLOCK_BYTES: usize = 32 * 1024;
const MAX_LINE_BYTES: usize = 2048;
const MAX_SPANS: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Token {
    Comment,
    Keyword,
    String,
    Literal,
    Function,
    Type,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Span {
    pub range: Range<usize>,
    pub token: Token,
}

pub(crate) struct Budget(usize);

impl Default for Budget {
    fn default() -> Self {
        Self(256 * 1024)
    }
}

impl Budget {
    pub fn highlight(&mut self, source: &str, language: &str) -> Vec<Span> {
        let language = language.to_ascii_lowercase();
        if source.is_empty()
            || source.len() > self.0.min(MAX_BLOCK_BYTES)
            || language.len() > 48
            || matches!(
                language.as_str(),
                "" | "text" | "txt" | "plain" | "plaintext"
            )
            || source
                .split_inclusive('\n')
                .any(|line| line.len() > MAX_LINE_BYTES)
        {
            return Vec::new();
        }
        static SYNTAXES: OnceLock<SyntaxSet> = OnceLock::new();
        let syntaxes = SYNTAXES.get_or_init(two_face::syntax::extra_newlines);
        let alias = match language.as_str() {
            "shell" | "bash" | "zsh" => "sh",
            "node" => "js",
            "c++" => "cpp",
            "c#" | "csharp" => "cs",
            "yml" => "yaml",
            _ => &language,
        };
        let Some(syntax) = syntaxes.find_syntax_by_token(alias) else {
            return Vec::new();
        };
        self.0 -= source.len();
        let mut parser = ParseState::new(syntax);
        let mut scopes = ScopeStack::new();
        let mut offset = 0;
        let mut spans: Vec<Span> = Vec::new();
        for line in source.split_inclusive('\n') {
            let Ok(operations) = parser.parse_line(line, syntaxes) else {
                return Vec::new();
            };
            for (range, op) in ScopeRangeIterator::new(&operations, line) {
                if scopes.apply(op).is_err() {
                    return Vec::new();
                }
                if range.is_empty() {
                    continue;
                }
                let Some(token) = classify(scopes.as_slice()) else {
                    continue;
                };
                let range = offset + range.start..offset + range.end;
                if source.get(range.clone()).is_none() {
                    return Vec::new();
                }
                if let Some(last) = spans.last_mut()
                    && last.token == token
                    && last.range.end == range.start
                {
                    last.range.end = range.end;
                } else if spans.len() == MAX_SPANS {
                    return Vec::new();
                } else {
                    spans.push(Span { range, token });
                }
            }
            offset += line.len();
        }
        spans
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_fence_tags_produce_tokens() {
        let mut budget = Budget::default();
        for (language, source) in [
            ("rust", "fn main() { let n = 42; }\n"),
            ("py", "def greet():\n    return 'hi'\n"),
            ("js", "const greet = () => 'hi';\n"),
            ("ts", "const greet: string = 'hi';\n"),
            ("tsx", "const element = <div title=\"hi\" />;\n"),
            ("bash", "if true; then echo \"hi\"; fi\n"),
            ("go", "package main\nfunc main() {}\n"),
            ("java", "public class Main {}\n"),
            ("c", "int main(void) { return 0; }\n"),
            ("c++", "constexpr int square(int n) { return n * n; }\n"),
            ("c#", "public class Main {}\n"),
            ("sql", "SELECT 'hi' FROM users;\n"),
            ("html", "<em title=\"hi\">text</em>\n"),
            ("css", "a { color: #006633; }\n"),
            ("json", "{\"x\": true}\n"),
            ("yml", "enabled: true\n"),
            ("toml", "enabled = true\n"),
        ] {
            let spans = budget.highlight(source, language);
            assert!(!spans.is_empty(), "no highlighting for {language}");
            assert!(spans.windows(2).all(|w| w[0].range.end <= w[1].range.start));
        }
    }

    #[test]
    fn multiline_unicode_code_and_plain_fallback() {
        let source = "/* A\n    注释 */\nfn main() { let s = \"东门\"; }\n";
        let mut budget = Budget::default();
        let spans = budget.highlight(source, "RuSt");
        for (text, token) in [
            ("注释", Token::Comment),
            ("fn", Token::Keyword),
            ("main", Token::Function),
            ("东门", Token::String),
        ] {
            assert!(
                spans
                    .iter()
                    .any(|span| span.token == token && source[span.range.clone()].contains(text)),
                "missing {token:?} for {text}: {spans:?}"
            );
        }
        for language in ["", "text", "not-a-real-grammar"] {
            assert!(budget.highlight(source, language).is_empty());
        }
        assert!(
            budget
                .highlight(&"x".repeat(MAX_LINE_BYTES + 1), "rust")
                .is_empty()
        );
        assert!(
            Budget(source.len() - 1)
                .highlight(source, "rust")
                .is_empty()
        );
    }
}

fn classify(scopes: &[Scope]) -> Option<Token> {
    use Token::*;
    static MAPPING: OnceLock<Vec<(Scope, Token)>> = OnceLock::new();
    let mapping = MAPPING.get_or_init(|| {
        [
            ("comment", Comment),
            ("keyword", Keyword),
            ("storage", Keyword),
            ("string", String),
            ("constant.numeric", Literal),
            ("constant.language", Literal),
            ("entity.name.function", Function),
            ("support.function", Function),
            ("variable.function", Function),
            ("entity.name.type", Type),
            ("entity.name.tag", Type),
            ("entity.other.attribute-name", Type),
            ("support.type", Type),
            ("support.class", Type),
        ]
        .into_iter()
        .map(|(scope, token)| (Scope::new(scope).expect("valid static scope"), token))
        .collect()
    });
    scopes.iter().rev().find_map(|&scope| {
        mapping
            .iter()
            .find_map(|&(prefix, token)| prefix.is_prefix_of(scope).then_some(token))
    })
}
