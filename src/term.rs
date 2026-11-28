//! Colors and editing for the terminal: the banner, colored results, and SQL highlighting
//! plus tab completion while typing in the REPL.
//!
//! Colors are off when output isn't a terminal (piped into a file or another program)
//! or when `NO_COLOR` is set.

use disql::{Output, output::display_value};
use gluesql_core::data::Value;
use rustyline::{
    Context, Helper,
    completion::{Completer, Pair},
    highlight::{CmdKind, Highlighter},
    hint::Hinter,
    validate::Validator,
};
use std::{
    borrow::Cow,
    io::IsTerminal,
    sync::{Arc, Mutex},
};

/// Whether to print colors.
pub fn colors_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if std::env::var_os("NO_COLOR").is_some() || !std::io::stdout().is_terminal() {
            return false;
        }
        #[cfg(windows)]
        {
            // Older Windows consoles need ANSI colors switched on first.
            if enable_ansi_support::enable_ansi_support().is_err() {
                return false;
            }
        }
        true
    })
}

// ANSI color codes. 256-color codes look the same in every terminal (unlike 24-bit colors).
const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const NULL_STYLE: &str = "\x1b[2;3m";
const BLURPLE: &str = "\x1b[38;5;63m";
const HEADER: &str = "\x1b[1;38;5;111m";
const NUMBER: &str = "\x1b[38;5;80m";
const TEXT_LIT: &str = "\x1b[38;5;114m";
const BOOL: &str = "\x1b[38;5;177m";
const TIME: &str = "\x1b[38;5;222m";
const JSON: &str = "\x1b[38;5;147m";
const KEYWORD: &str = "\x1b[1;38;5;75m";
const PLACEHOLDER: &str = "\x1b[38;5;177m";
const GREEN: &str = "\x1b[38;5;78m";
const YELLOW: &str = "\x1b[38;5;221m";
const RED: &str = "\x1b[1;38;5;203m";

fn paint(on: bool, style: &str, text: &str) -> String {
    if on {
        format!("{style}{text}{RESET}")
    } else {
        text.to_owned()
    }
}

/// The big DisQL logo, in a blurple gradient.
pub fn banner() -> String {
    const ART: [&str; 6] = [
        "██████╗ ██╗███████╗ ██████╗ ██╗     ",
        "██╔══██╗██║██╔════╝██╔═══██╗██║     ",
        "██║  ██║██║███████╗██║   ██║██║     ",
        "██║  ██║██║╚════██║██║▄▄ ██║██║     ",
        "██████╔╝██║███████║╚██████╔╝███████╗",
        "╚═════╝ ╚═╝╚══════╝ ╚══▀▀═╝ ╚══════╝",
    ];
    const GRADIENT: [u8; 6] = [105, 99, 63, 62, 61, 60];
    let on = colors_enabled();
    let mut out = String::from("\n");
    for (line, color) in ART.iter().zip(GRADIENT) {
        if on {
            out.push_str(&format!("  \x1b[38;5;{color}m{line}{RESET}\n"));
        } else {
            out.push_str(&format!("  {line}\n"));
        }
    }
    out.push_str(&format!(
        "  {}  {}\n",
        paint(on, BOLD, &format!("v{}", env!("CARGO_PKG_VERSION"))),
        paint(on, DIM, "a SQL database stored on Discord")
    ));
    out
}

pub fn success(text: &str) -> String {
    let on = colors_enabled();
    format!("{} {}", paint(on, GREEN, "✔"), paint(on, BOLD, text))
}

pub fn error(text: &str) -> String {
    let on = colors_enabled();
    format!("{} {}", paint(on, RED, "✘ error:"), text)
}

pub fn warning(text: &str) -> String {
    let on = colors_enabled();
    format!("{} {}", paint(on, YELLOW, "⚠"), text)
}

pub fn dim(text: &str) -> String {
    paint(colors_enabled(), DIM, text)
}

fn value_style(v: &Value) -> Option<&'static str> {
    Some(match v {
        Value::Null => NULL_STYLE,
        Value::Bool(_) => BOOL,
        Value::Str(_) | Value::Uuid(_) | Value::Inet(_) => return None,
        Value::Date(_) | Value::Time(_) | Value::Timestamp(_) | Value::Interval(_) => TIME,
        Value::Map(_) | Value::List(_) | Value::Point(_) | Value::Bytea(_) => JSON,
        _ => NUMBER,
    })
}

fn is_number(v: &Value) -> bool {
    matches!(
        v,
        Value::I8(_)
            | Value::I16(_)
            | Value::I32(_)
            | Value::I64(_)
            | Value::I128(_)
            | Value::U8(_)
            | Value::U16(_)
            | Value::U32(_)
            | Value::U64(_)
            | Value::U128(_)
            | Value::F32(_)
            | Value::F64(_)
            | Value::Decimal(_)
    )
}

/// Prints a result: a table for rows, `✔ INSERT 3` for everything else.
pub fn render(output: &Output) -> String {
    let on = colors_enabled();
    match output {
        Output::Done { tag, rows: Some(n) } => success(&format!("{tag} {n}")),
        Output::Done { tag, rows: None } => success(tag),
        // Problems reported by triggers.
        Output::Rows { labels, rows } if labels.len() == 1 && labels[0] == "notice" => rows
            .iter()
            .map(|r| warning(&display_value(&r[0])))
            .collect::<Vec<_>>()
            .join("\n"),
        Output::Rows { labels, rows } => {
            let cells: Vec<Vec<String>> = rows
                .iter()
                .map(|r| {
                    r.iter()
                        .map(|v| display_value(v).replace('\n', "\\n").replace('\r', ""))
                        .collect()
                })
                .collect();
            let mut widths: Vec<usize> = labels.iter().map(|l| l.chars().count()).collect();
            for row in &cells {
                for (i, c) in row.iter().enumerate() {
                    if let Some(w) = widths.get_mut(i) {
                        *w = (*w).max(c.chars().count());
                    }
                }
            }
            let bar = paint(on, DIM, "│");
            let mut out = String::new();
            // Header
            let header: Vec<String> = labels
                .iter()
                .zip(&widths)
                .map(|(l, w)| paint(on, HEADER, &format!("{l:<w$}")))
                .collect();
            out.push_str(&format!(" {} \n", header.join(&format!(" {bar} "))));
            let line: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
            out.push_str(&paint(on, DIM, &line.join("┼")));
            out.push('\n');
            // Rows
            for (row, values) in cells.iter().zip(rows) {
                let parts: Vec<String> = row
                    .iter()
                    .zip(&widths)
                    .zip(values)
                    .map(|((c, w), v)| {
                        let padded = if is_number(v) {
                            format!("{c:>w$}")
                        } else {
                            format!("{c:<w$}")
                        };
                        match value_style(v) {
                            Some(style) => paint(on, style, &padded),
                            None => padded,
                        }
                    })
                    .collect();
                out.push_str(&format!(" {} \n", parts.join(&format!(" {bar} "))));
            }
            let n = rows.len();
            out.push_str(&paint(
                on,
                DIM,
                &format!("({n} row{})", if n == 1 { "" } else { "s" }),
            ));
            out
        }
    }
}

// ------------------------------------------------------------------ REPL editing

const KEYWORDS: &[&str] = &[
    "ADD",
    "AFTER",
    "ALL",
    "ALTER",
    "AND",
    "AS",
    "ASC",
    "AVG",
    "BEGIN",
    "BETWEEN",
    "BOOLEAN",
    "BY",
    "BYTEA",
    "CALL",
    "CASE",
    "CAST",
    "COLUMN",
    "COLUMNS",
    "COMMIT",
    "COUNT",
    "CREATE",
    "DATE",
    "DECIMAL",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DO",
    "DROP",
    "ELSE",
    "END",
    "EXISTS",
    "FALSE",
    "FLOAT",
    "FROM",
    "FUNCTION",
    "GROUP",
    "HAVING",
    "IF",
    "IN",
    "INDEX",
    "INNER",
    "INSERT",
    "INT",
    "INTERVAL",
    "INTO",
    "IS",
    "JOIN",
    "KEY",
    "LEFT",
    "LIKE",
    "LIMIT",
    "LIST",
    "MAP",
    "MAX",
    "MIN",
    "NOT",
    "NOTIFY",
    "NOW",
    "NULL",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "PRIMARY",
    "PROCEDURE",
    "PROCEDURES",
    "REFERENCES",
    "RENAME",
    "REPLACE",
    "ROLLBACK",
    "SELECT",
    "SET",
    "SHOW",
    "SUM",
    "TABLE",
    "TABLES",
    "TEXT",
    "THEN",
    "TIME",
    "TIMESTAMP",
    "TO",
    "TRIGGER",
    "TRIGGERS",
    "TRUE",
    "UNIQUE",
    "UPDATE",
    "UUID",
    "VALUES",
    "WHEN",
    "WHERE",
    "WITH",
];

fn is_keyword(word: &str) -> bool {
    KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(word))
}

/// Colors SQL without changing any characters (so the cursor stays in the right place).
pub fn highlight_sql(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len() * 2);
    let mut i = 0;
    let push = |out: &mut String, style: &str, s: &[char]| {
        out.push_str(style);
        out.extend(s);
        out.push_str(RESET);
    };
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            let mut j = i + 1;
            while j < chars.len() {
                if chars[j] == '\'' {
                    if chars.get(j + 1) == Some(&'\'') {
                        j += 2;
                        continue;
                    }
                    j += 1;
                    break;
                }
                j += 1;
            }
            push(&mut out, TEXT_LIT, &chars[i..j.min(chars.len())]);
            i = j.min(chars.len());
        } else if c == '-' && chars.get(i + 1) == Some(&'-') {
            push(&mut out, DIM, &chars[i..]);
            i = chars.len();
        } else if c.is_ascii_digit()
            && (i == 0 || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_'))
        {
            let mut j = i;
            while j < chars.len() && (chars[j].is_ascii_digit() || chars[j] == '.') {
                j += 1;
            }
            push(&mut out, NUMBER, &chars[i..j]);
            i = j;
        } else if c.is_alphabetic() || c == '_' {
            let mut j = i;
            while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            let word: String = chars[i..j].iter().collect();
            if is_keyword(&word) {
                push(&mut out, KEYWORD, &chars[i..j]);
            } else {
                out.push_str(&word);
            }
            i = j;
        } else if (c == ':' || c == '$')
            && chars
                .get(i + 1)
                .is_some_and(|n| n.is_alphanumeric() || *n == '$' || *n == '_')
            && (i == 0 || chars[i - 1] != ':')
        {
            let mut j = i + 1;
            while j < chars.len()
                && (chars[j].is_alphanumeric()
                    || chars[j] == '_'
                    || chars[j] == '.'
                    || chars[j] == '$')
            {
                j += 1;
            }
            push(&mut out, PLACEHOLDER, &chars[i..j]);
            i = j;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// What the REPL knows about the database, for tab completion. Refreshed after each statement.
#[derive(Default, Clone)]
pub struct Names {
    pub tables: Vec<String>,
    pub columns: Vec<String>,
}

pub struct ReplHelper {
    pub colors: bool,
    pub names: Arc<Mutex<Names>>,
}

impl Completer for ReplHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let start = line[..pos]
            .char_indices()
            .rev()
            .find(|(_, c)| !(c.is_alphanumeric() || *c == '_'))
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        let typed = &line[start..pos];
        if typed.is_empty() {
            return Ok((pos, Vec::new()));
        }
        let lower = typed.to_lowercase();
        // Keep the case the user is typing in: `sel` → `select`, `SEL` → `SELECT`.
        let upper_case = typed.chars().all(|c| !c.is_lowercase());
        let names = self.names.lock().unwrap();
        let mut out: Vec<Pair> = Vec::new();
        let mut add = |word: String| {
            if word.to_lowercase().starts_with(&lower) && !out.iter().any(|p| p.replacement == word)
            {
                out.push(Pair {
                    display: word.clone(),
                    replacement: word,
                });
            }
        };
        for t in &names.tables {
            add(t.clone());
        }
        for c in &names.columns {
            add(c.clone());
        }
        for k in KEYWORDS {
            add(if upper_case {
                k.to_string()
            } else {
                k.to_lowercase()
            });
        }
        Ok((start, out))
    }
}

impl Hinter for ReplHelper {
    type Hint = String;
}

impl Validator for ReplHelper {}

impl Highlighter for ReplHelper {
    fn highlight<'l>(&self, line: &'l str, _pos: usize) -> Cow<'l, str> {
        if self.colors && !line.trim_start().starts_with('.') {
            Cow::Owned(highlight_sql(line))
        } else {
            Cow::Borrowed(line)
        }
    }

    fn highlight_prompt<'b, 's: 'b, 'p: 'b>(
        &'s self,
        prompt: &'p str,
        _default: bool,
    ) -> Cow<'b, str> {
        if !self.colors {
            return Cow::Borrowed(prompt);
        }
        let style = if prompt.contains('*') {
            YELLOW // inside a transaction
        } else if prompt.contains("...") {
            DIM
        } else {
            BLURPLE
        };
        Cow::Owned(format!("{BOLD}{style}{prompt}{RESET}"))
    }

    fn highlight_char(&self, _line: &str, _pos: usize, kind: CmdKind) -> bool {
        self.colors && kind != CmdKind::MoveCursor
    }
}

impl Helper for ReplHelper {}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                for c in chars.by_ref() {
                    if c == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn highlighting_keeps_the_text() {
        for sql in [
            "SELECT * FROM users WHERE name = 'it''s' AND age > 30.5 -- comment",
            "CALL p(:id, $1); select x1 from t2",
            "unterminated 'string",
        ] {
            let h = highlight_sql(sql);
            assert_eq!(strip(&h), sql);
            assert!(h.contains("\x1b["));
        }
    }
}
