//! DisQL's own commands, on top of normal SQL: triggers and stored procedures.
//!
//! ```sql
//! -- Post in #signups every time someone is added to `users`
//! CREATE TRIGGER welcome AFTER INSERT ON users NOTIFY signups 'New user: {new.name}';
//!
//! -- Run SQL when rows change. :new.col and :old.col are the row's values.
//! CREATE TRIGGER audit AFTER UPDATE OR DELETE ON users
//!     DO INSERT INTO audit_log VALUES (:old.id, 'changed');
//!
//! -- A saved list of statements you can run by name, with parameters.
//! CREATE PROCEDURE add_user(name, age) AS $$
//!     INSERT INTO users VALUES (:name, :age);
//!     SELECT * FROM users WHERE name = :name;
//! $$;
//! CALL add_user('bob', 30);
//!
//! SHOW TRIGGERS;  SHOW PROCEDURES;  DROP TRIGGER welcome;  DROP PROCEDURE add_user;
//! ```

use crate::{
    error::{DisqlError, Result},
    storage::ChangeKind,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerAction {
    /// Post a message in a channel. `{new.col}` / `{old.col}` / `{col}` are filled in.
    Notify { channel: String, text: String },
    /// Run a SQL statement. `:new.col` / `:old.col` are filled in as SQL values.
    Sql { sql: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trigger {
    pub name: String,
    pub table: String,
    pub events: Vec<String>,
    pub action: TriggerAction,
}

impl Trigger {
    pub fn fires_on(&self, table: &str, kind: ChangeKind) -> bool {
        self.table.eq_ignore_ascii_case(table)
            && self
                .events
                .iter()
                .any(|e| e.eq_ignore_ascii_case(kind.as_str()))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Procedure {
    pub name: String,
    pub params: Vec<String>,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    CreateTrigger {
        trigger: Trigger,
        replace: bool,
    },
    DropTrigger {
        name: String,
        if_exists: bool,
    },
    ShowTriggers,
    CreateProcedure {
        procedure: Procedure,
        replace: bool,
    },
    DropProcedure {
        name: String,
        if_exists: bool,
    },
    ShowProcedures,
    /// `CALL name(args)`. The arguments are SQL expressions, worked out before running.
    Call {
        name: String,
        args: String,
    },
}

/// Splits SQL text into statements at `;`, ignoring semicolons inside quotes,
/// `$$ ... $$` blocks and comments.
pub fn split_statements(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = sql.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' | '"' | '`' => {
                let end = skip_quoted(&chars, i);
                current.extend(&chars[i..end]);
                i = end;
                continue;
            }
            '$' if chars.get(i + 1) == Some(&'$') => {
                let end = find_dollar_end(&chars, i + 2).map_or(chars.len(), |e| e + 2);
                current.extend(&chars[i..end]);
                i = end;
                continue;
            }
            '-' if chars.get(i + 1) == Some(&'-') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                    i += 1;
                }
                i += 2;
                continue;
            }
            ';' => {
                push_statement(&mut out, &mut current);
            }
            _ => current.push(c),
        }
        i += 1;
    }
    push_statement(&mut out, &mut current);
    out
}

fn push_statement(out: &mut Vec<String>, current: &mut String) {
    let s = current.trim();
    if !s.is_empty() {
        out.push(s.to_owned());
    }
    current.clear();
}

/// Index just past the quoted string starting at `start`. `''` inside means a literal quote.
fn skip_quoted(chars: &[char], start: usize) -> usize {
    let q = chars[start];
    let mut i = start + 1;
    while i < chars.len() {
        if chars[i] == q {
            if chars.get(i + 1) == Some(&q) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    chars.len()
}

fn find_dollar_end(chars: &[char], from: usize) -> Option<usize> {
    (from..chars.len().saturating_sub(1)).find(|&i| chars[i] == '$' && chars[i + 1] == '$')
}

/// Replaces `:name` placeholders outside of quotes. `lookup` gets the name (which may contain
/// dots, like `new.id`) and returns the SQL to put in, or `None` to leave it alone.
pub fn substitute_sql(sql: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' || c == '"' || c == '`' {
            let end = skip_quoted(&chars, i);
            out.extend(&chars[i..end]);
            i = end;
            continue;
        }
        let prev_colon = i > 0 && chars[i - 1] == ':';
        let next_ident = chars
            .get(i + 1)
            .is_some_and(|c| c.is_alphabetic() || *c == '_');
        if c == ':' && !prev_colon && next_ident {
            let mut end = i + 1;
            while end < chars.len()
                && (chars[end].is_alphanumeric() || chars[end] == '_' || chars[end] == '.')
            {
                end += 1;
            }
            let name: String = chars[i + 1..end].iter().collect();
            let name = name.trim_end_matches('.');
            if let Some(value) = lookup(name) {
                out.push_str(&value);
                i += 1 + name.chars().count();
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Fills in `{name}` placeholders in plain text (for `NOTIFY`).
pub fn substitute_text(text: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('}') {
            Some(end) => {
                let name = after[..end].trim();
                match lookup(name) {
                    Some(v) => out.push_str(&v),
                    None => out.push_str(&rest[start..start + end + 2]),
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// A small tokenizer for DisQL commands. Words, quoted strings and punctuation.
struct Tokens<'a> {
    src: &'a str,
    pos: usize,
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(String),
    Str(String),
    Punct(char),
}

impl<'a> Tokens<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    fn skip_ws(&mut self) {
        let rest = &self.src[self.pos..];
        self.pos += rest.len() - rest.trim_start().len();
    }

    /// The rest of the input, not yet read.
    fn rest(&mut self) -> &'a str {
        self.skip_ws();
        &self.src[self.pos..]
    }

    fn next(&mut self) -> Option<Tok> {
        self.skip_ws();
        let rest = &self.src[self.pos..];
        let c = rest.chars().next()?;
        if c == '\'' || c == '"' {
            let chars: Vec<char> = rest.chars().collect();
            let end = skip_quoted(&chars, 0);
            let raw: String = chars[1..end.saturating_sub(1).max(1)].iter().collect();
            self.pos += chars[..end].iter().map(|c| c.len_utf8()).sum::<usize>();
            let q = c.to_string();
            return Some(Tok::Str(raw.replace(&format!("{q}{q}"), &q)));
        }
        if c.is_alphanumeric() || c == '_' || c == '#' || c == '$' {
            let len: usize = rest
                .chars()
                .take_while(|c| {
                    c.is_alphanumeric() || *c == '_' || *c == '#' || *c == '-' || *c == '$'
                })
                .map(|c| c.len_utf8())
                .sum();
            self.pos += len;
            return Some(Tok::Word(rest[..len].to_owned()));
        }
        self.pos += c.len_utf8();
        Some(Tok::Punct(c))
    }

    fn peek(&mut self) -> Option<Tok> {
        let pos = self.pos;
        let t = self.next();
        self.pos = pos;
        t
    }

    fn keyword(&mut self, kw: &str) -> bool {
        match self.peek() {
            Some(Tok::Word(w)) if w.eq_ignore_ascii_case(kw) => {
                self.next();
                true
            }
            _ => false,
        }
    }

    fn expect_keyword(&mut self, kw: &str) -> Result<()> {
        if self.keyword(kw) {
            Ok(())
        } else {
            Err(DisqlError::Command(format!(
                "expected `{kw}` near `{}`",
                truncate(self.rest(), 30)
            )))
        }
    }

    fn name(&mut self, what: &str) -> Result<String> {
        match self.next() {
            Some(Tok::Word(w)) | Some(Tok::Str(w)) => Ok(w),
            _ => Err(DisqlError::Command(format!("expected a {what}"))),
        }
    }

    fn punct(&mut self, p: char) -> bool {
        if self.peek() == Some(Tok::Punct(p)) {
            self.next();
            true
        } else {
            false
        }
    }
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Reads a DisQL command. Returns `None` for anything that isn't one (normal SQL).
pub fn parse_command(stmt: &str) -> Result<Option<Command>> {
    let mut t = Tokens::new(stmt);
    let first = match t.next() {
        Some(Tok::Word(w)) => w.to_ascii_uppercase(),
        _ => return Ok(None),
    };
    match first.as_str() {
        "CREATE" => {
            let replace = if t.keyword("OR") {
                t.expect_keyword("REPLACE")?;
                true
            } else {
                false
            };
            if t.keyword("TRIGGER") {
                Ok(Some(Command::CreateTrigger {
                    trigger: parse_trigger(&mut t)?,
                    replace,
                }))
            } else if t.keyword("PROCEDURE") {
                Ok(Some(Command::CreateProcedure {
                    procedure: parse_procedure(&mut t)?,
                    replace,
                }))
            } else {
                Ok(None)
            }
        }
        "DROP" => {
            let is_trigger = t.keyword("TRIGGER");
            let is_proc = !is_trigger && t.keyword("PROCEDURE");
            if !is_trigger && !is_proc {
                return Ok(None);
            }
            let if_exists = if t.keyword("IF") {
                t.expect_keyword("EXISTS")?;
                true
            } else {
                false
            };
            let name = t.name("name")?;
            Ok(Some(if is_trigger {
                Command::DropTrigger { name, if_exists }
            } else {
                Command::DropProcedure { name, if_exists }
            }))
        }
        "SHOW" => {
            if t.keyword("TRIGGERS") {
                Ok(Some(Command::ShowTriggers))
            } else if t.keyword("PROCEDURES") {
                Ok(Some(Command::ShowProcedures))
            } else {
                Ok(None)
            }
        }
        "CALL" => {
            let name = t.name("procedure name")?;
            let rest = t.rest().trim();
            let args = if rest.is_empty() {
                String::new()
            } else {
                let inner = rest
                    .strip_prefix('(')
                    .and_then(|r| r.strip_suffix(')'))
                    .ok_or_else(|| {
                        DisqlError::Command("write CALL name(arg1, arg2, ...)".into())
                    })?;
                inner.trim().to_owned()
            };
            Ok(Some(Command::Call { name, args }))
        }
        _ => Ok(None),
    }
}

fn parse_trigger(t: &mut Tokens) -> Result<Trigger> {
    let name = t.name("trigger name")?;
    t.expect_keyword("AFTER")?;
    let mut events = Vec::new();
    loop {
        let ev = t
            .name("event (INSERT, UPDATE or DELETE)")?
            .to_ascii_uppercase();
        if !matches!(ev.as_str(), "INSERT" | "UPDATE" | "DELETE") {
            return Err(DisqlError::Command(format!(
                "unknown trigger event `{ev}`: use INSERT, UPDATE or DELETE"
            )));
        }
        events.push(ev);
        if !t.keyword("OR") && !t.punct(',') {
            break;
        }
    }
    t.expect_keyword("ON")?;
    let table = t.name("table name")?;
    let action = if t.keyword("NOTIFY") {
        let channel = t.name("channel")?;
        let text = match t.next() {
            Some(Tok::Str(s)) => s,
            _ => {
                return Err(DisqlError::Command(
                    "NOTIFY needs a message in quotes".into(),
                ));
            }
        };
        TriggerAction::Notify {
            channel: channel.trim_start_matches('#').to_owned(),
            text,
        }
    } else if t.keyword("DO") {
        let sql = unwrap_dollar(t.rest()).to_owned();
        if sql.is_empty() {
            return Err(DisqlError::Command(
                "DO needs a SQL statement after it".into(),
            ));
        }
        TriggerAction::Sql { sql }
    } else {
        return Err(DisqlError::Command(
            "a trigger needs NOTIFY <channel> '<message>' or DO <sql>".into(),
        ));
    };
    Ok(Trigger {
        name,
        table,
        events,
        action,
    })
}

fn parse_procedure(t: &mut Tokens) -> Result<Procedure> {
    let name = t.name("procedure name")?;
    let mut params = Vec::new();
    if t.punct('(') && !t.punct(')') {
        loop {
            params.push(t.name("parameter name")?);
            // Allow types after the name (`name TEXT`); they're ignored.
            while let Some(Tok::Word(_)) = t.peek() {
                t.next();
            }
            if t.punct(')') {
                break;
            }
            if !t.punct(',') {
                return Err(DisqlError::Command("expected `,` or `)`".into()));
            }
        }
    }
    t.expect_keyword("AS")?;
    let body = unwrap_dollar(t.rest()).to_owned();
    if body.is_empty() {
        return Err(DisqlError::Command("the procedure has no body".into()));
    }
    Ok(Procedure { name, params, body })
}

fn unwrap_dollar(s: &str) -> &str {
    let s = s.trim();
    s.strip_prefix("$$")
        .and_then(|s| s.strip_suffix("$$"))
        .unwrap_or(s)
        .trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_statements() {
        let s = split_statements(
            "SELECT 'a;b'; -- c;d\nINSERT INTO t VALUES (1);; CREATE PROCEDURE p AS $$ A; B $$; /* x; */ SELECT 1",
        );
        assert_eq!(
            s,
            vec![
                "SELECT 'a;b'",
                "INSERT INTO t VALUES (1)",
                "CREATE PROCEDURE p AS $$ A; B $$",
                "SELECT 1"
            ]
        );
    }

    #[test]
    fn parses_triggers() {
        let c = parse_command(
            "create trigger hi after insert or delete on users notify #general 'hi {new.name}'",
        )
        .unwrap();
        assert_eq!(
            c,
            Some(Command::CreateTrigger {
                replace: false,
                trigger: Trigger {
                    name: "hi".into(),
                    table: "users".into(),
                    events: vec!["INSERT".into(), "DELETE".into()],
                    action: TriggerAction::Notify {
                        channel: "general".into(),
                        text: "hi {new.name}".into()
                    }
                }
            })
        );
        let c = parse_command(
            "CREATE OR REPLACE TRIGGER a AFTER UPDATE ON t DO INSERT INTO log VALUES (:new.id)",
        )
        .unwrap();
        let Some(Command::CreateTrigger {
            trigger,
            replace: true,
        }) = c
        else {
            panic!()
        };
        assert_eq!(
            trigger.action,
            TriggerAction::Sql {
                sql: "INSERT INTO log VALUES (:new.id)".into()
            }
        );
        assert!(parse_command("CREATE TRIGGER a AFTER SELECT ON t DO x").is_err());
        assert_eq!(parse_command("CREATE TABLE t (a INT)").unwrap(), None);
    }

    #[test]
    fn parses_procedures() {
        let c = parse_command("CREATE PROCEDURE add(name TEXT, age) AS $$ INSERT INTO t VALUES (:name, :age); SELECT 1 $$").unwrap();
        assert_eq!(
            c,
            Some(Command::CreateProcedure {
                replace: false,
                procedure: Procedure {
                    name: "add".into(),
                    params: vec!["name".into(), "age".into()],
                    body: "INSERT INTO t VALUES (:name, :age); SELECT 1".into()
                }
            })
        );
        assert_eq!(
            parse_command("CALL add('x', 1 + 2)").unwrap(),
            Some(Command::Call {
                name: "add".into(),
                args: "'x', 1 + 2".into()
            })
        );
        assert_eq!(
            parse_command("call noargs").unwrap(),
            Some(Command::Call {
                name: "noargs".into(),
                args: "".into()
            })
        );
    }

    #[test]
    fn substitutes() {
        let f = |n: &str| match n {
            "new.id" => Some("5".to_string()),
            "name" => Some("'o''k'".to_string()),
            _ => None,
        };
        assert_eq!(
            substitute_sql("SELECT :new.id, :name, ':name', a::INT, :other", f),
            "SELECT 5, 'o''k', ':name', a::INT, :other"
        );
        assert_eq!(substitute_text("id={new.id} {nope} {", f), "id=5 {nope} {");
    }
}
