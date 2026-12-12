//! Fenced code is lexed once into the same UTF-8 spans as inline markdown.
//! No language guessing, HTML, source rewriting or code execution.
use super::{MarkdownTokens, StyleAttr, StyledSpan};

#[derive(Clone, Copy)]
enum Role {
    Keyword,
    String,
    Literal,
    Comment,
    Function,
}

pub(super) const COLORS: [&str; 5] = [
    "color.primary",
    "color.success",
    "color.caution",
    "color.on_surface.variant",
    "color.on_primary.container",
];

struct Language {
    comment: &'static str,
    keywords: &'static str,
    literals: &'static str,
}
impl Language {
    fn named(info: &str) -> Option<Self> {
        const JS: &str = "async await break case catch class const continue default delete do else export extends finally for from function if import in instanceof let new of return static switch this throw try typeof var void while yield";
        let (comment, keywords, literals) = match info
            .split_whitespace()
            .next()?
            .to_ascii_lowercase()
            .as_str()
        {
            "python" | "py" => (
                "#",
                "and as assert async await break case class continue def del elif else except finally for from global if import in is lambda match nonlocal not or pass raise return try while with yield",
                "True False None",
            ),
            "rust" | "rs" => (
                "//",
                "as async await break const continue crate dyn else enum extern fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait type unsafe use where while",
                "true false None Some Ok Err",
            ),
            "javascript" | "js" | "jsx" => ("//", JS, "true false null undefined"),
            "typescript" | "ts" | "tsx" => (
                "//",
                "async await break case catch class const continue default delete do else export extends finally for from function if import in instanceof let new of return static switch this throw try typeof var void while yield as declare enum implements interface keyof namespace private public readonly type unknown number string boolean",
                "true false null undefined",
            ),
            "go" | "golang" => (
                "//",
                "break case chan const continue default defer else fallthrough for func go goto if import interface map package range return select struct switch type var",
                "true false nil",
            ),
            "sql" => (
                "--",
                "SELECT DISTINCT FROM WHERE GROUP BY HAVING ORDER ASC DESC LIMIT OFFSET JOIN INNER LEFT OUTER RIGHT ON AS AND OR NOT IN IS LIKE WITH UNION ALL INSERT INTO VALUES UPDATE SET DELETE CREATE TABLE DROP ALTER CASE WHEN THEN ELSE END RETURNING",
                "TRUE FALSE NULL",
            ),
            "bash" | "sh" | "shell" | "zsh" => (
                "#",
                "if then else elif fi case esac do done while for in until function return exit export local readonly",
                "true false",
            ),
            "yaml" | "yml" | "toml" => ("#", "", "true false null"),
            "json" => ("", "", "true false null"),
            _ => return None,
        };
        Some(Self {
            comment,
            keywords,
            literals,
        })
    }

    /// Consume at least one full character, even on incomplete streamed input.
    fn next(&self, source: &str) -> (usize, Option<Role>) {
        let first = source.as_bytes()[0];
        if !self.comment.is_empty() && source.starts_with(self.comment) {
            return (
                source.find('\n').unwrap_or(source.len()),
                Some(Role::Comment),
            );
        }
        if matches!(self.comment, "--" | "//") && source.starts_with("/*") {
            return (
                source[2..].find("*/").map_or(source.len(), |i| i + 4),
                Some(Role::Comment),
            );
        }
        if matches!(first, b'"' | b'\'' | b'`') {
            let mut escaped = false;
            for (i, b) in source.bytes().enumerate().skip(1) {
                if b == b'\n' && first != b'`' {
                    return (i, Some(Role::String));
                }
                if !escaped && b == first {
                    return (i + 1, Some(Role::String));
                }
                escaped = !escaped && b == b'\\';
            }
            return (source.len(), Some(Role::String));
        }
        let n = source
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'))
            .count();
        if n == 0 {
            return (source.chars().next().unwrap().len_utf8(), None);
        }
        let word = &source[..n];
        let contains = |list: &str| {
            list.split_ascii_whitespace().any(|w| {
                if self.comment == "--" {
                    word.eq_ignore_ascii_case(w)
                } else {
                    word == w
                }
            })
        };
        let role = if first.is_ascii_digit() || contains(self.literals) {
            Role::Literal
        } else if contains(self.keywords) {
            Role::Keyword
        } else if source[n..].starts_with('(') {
            Role::Function
        } else {
            return (n, None);
        };
        (n, Some(role))
    }
}

pub(super) fn code(
    spans: &mut Vec<StyledSpan>,
    source: &str,
    start: usize,
    info: &str,
    tokens: &MarkdownTokens,
) {
    let base = StyleAttr {
        monospace: tokens.code_monospace,
        color: tokens.code_color,
        background_color: tokens.code_background,
        ..StyleAttr::plain()
    };
    let mut cursor = 0;
    // Bound additional shaping/backdrop work for token-dense input. The tail
    // retains the ordinary code style and remains fully selectable.
    if let Some(language) = Language::named(info) {
        let mut i = 0;
        while i < source.len() && spans.len() < 1024 {
            let (len, role) = language.next(&source[i..]);
            if let Some(role) = role.filter(|r| tokens.syntax_colors[*r as usize].is_some()) {
                if cursor < i {
                    spans.push(StyledSpan {
                        start_byte: start + cursor,
                        end_byte: start + i,
                        attr: base.clone(),
                    });
                }
                spans.push(StyledSpan {
                    start_byte: start + i,
                    end_byte: start + i + len,
                    attr: StyleAttr {
                        color: tokens.syntax_colors[role as usize],
                        italic: matches!(role, Role::Comment),
                        ..base.clone()
                    },
                });
                cursor = i + len;
            }
            i += len;
        }
    }
    if cursor < source.len() {
        spans.push(StyledSpan {
            start_byte: start + cursor,
            end_byte: start + source.len(),
            attr: base,
        });
    }
}
