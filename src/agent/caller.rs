//! How a plan's SQL uses the caller (`:auth_user`, `:auth_role`), read from its tokens. A copy of
//! TLB's `verify::caller_uses_sql`, kept the same so that a plan TUD accepts isn't refused for it
//! there after the compilation was paid for.

/// Why a statement uses the caller in an expression of its own, if it does: the tokens around
/// the place. A statement may only compare the caller with a column (`owner_id = :auth_user`,
/// `IS`, `<>`), test it against a subquery (`:auth_user IN (SELECT member_id ...)`), or use it
/// as a value (in `VALUES`, an `IN` list, `SET`, or a list of columns). Anything else (a
/// comparison with a literal, `typeof`, `CAST`, arithmetic, `LIKE`, `CASE`, a function) can tell
/// one caller from another by something other than what they own.
pub fn caller_uses_sql(sql: &str) -> Result<(), String> {
    let t = tokens(sql);
    let word = |i: usize| match t.get(i) {
        Some(Token::Word(w)) => Some(w.as_str()),
        _ => None,
    };
    let is = |i: usize, token: &Token| t.get(i) == Some(token);
    let plain = |j: usize| {
        matches!(t.get(j), Some(Token::Ident)) || word(j).is_some_and(|w| !is_keyword(w))
    };
    // A column, `col` or `t.col`, ending at `i`; gives where it starts.
    let column_ending = |i: usize| -> Option<usize> {
        if !plain(i) {
            return None;
        }
        if i >= 2 && is(i - 1, &Token::Dot) && plain(i - 2) {
            Some(i - 2)
        } else {
            Some(i)
        }
    };
    // A column starting at `i`; gives where it ends.
    let column_starting = |i: usize| -> Option<usize> {
        if !plain(i) || is(i + 1, &Token::Open) {
            return None;
        }
        if is(i + 1, &Token::Dot) && plain(i + 2) {
            Some(i + 2)
        } else {
            Some(i)
        }
    };
    // A comparison that ends at `i` (gives where it starts) or starts at `i` (gives where it ends).
    let comparison_ending = |i: usize| -> Option<usize> {
        match t.get(i) {
            Some(Token::Op(op)) if ["=", "==", "<>", "!="].contains(&op.as_str()) => Some(i),
            Some(Token::Word(w)) if w == "IS" => Some(i),
            Some(Token::Word(w)) if w == "NOT" && i >= 1 && word(i - 1) == Some("IS") => {
                Some(i - 1)
            }
            _ => None,
        }
    };
    let comparison_starting = |i: usize| -> Option<usize> {
        match t.get(i) {
            Some(Token::Op(op)) if ["=", "==", "<>", "!="].contains(&op.as_str()) => Some(i),
            Some(Token::Word(w)) if w == "IS" => {
                Some(if word(i + 1) == Some("NOT") { i + 1 } else { i })
            }
            _ => None,
        }
    };
    let opens = |i: usize| -> bool {
        i == usize::MAX
            || matches!(t.get(i), Some(Token::Open) | Some(Token::Comma))
            || word(i).is_some_and(|w| {
                [
                    "WHERE", "AND", "OR", "ON", "WHEN", "THEN", "ELSE", "SET", "HAVING", "NOT",
                ]
                .contains(&w)
            })
    };
    let closes = |i: usize| -> bool {
        i >= t.len()
            || matches!(
                t.get(i),
                Some(Token::Close) | Some(Token::Comma) | Some(Token::End)
            )
            || word(i).is_some_and(|w| {
                [
                    "AND",
                    "OR",
                    "WHERE",
                    "RETURNING",
                    "ORDER",
                    "GROUP",
                    "LIMIT",
                    "THEN",
                    "WHEN",
                    "ELSE",
                    "END",
                    "FROM",
                    "UNION",
                    "HAVING",
                    "ON",
                ]
                .contains(&w)
            })
    };
    let before = |i: usize| if i == 0 { usize::MAX } else { i - 1 };

    // Where each parenthesis opened, and what kind it is; and the clause at each depth.
    let mut parens: Vec<Paren> = Vec::new();
    let mut clause: Vec<&str> = vec![""];
    let mut last_closed: Option<Paren> = None;
    for (i, token) in t.iter().enumerate() {
        match token {
            Token::Open => {
                let kind = match t.get(before(i)) {
                    Some(Token::Word(w)) if w == "VALUES" || w == "IN" => Paren::List,
                    Some(Token::Comma)
                        if last_closed == Some(Paren::List) && word(i + 1) != Some("SELECT") =>
                    {
                        Paren::List
                    }
                    Some(Token::Word(w)) if !is_keyword(w) => Paren::Call,
                    Some(Token::Word(w))
                        if ["CAST", "COALESCE", "IFNULL", "EXISTS"].contains(&w.as_str()) =>
                    {
                        Paren::Call
                    }
                    _ => Paren::Group,
                };
                parens.push(kind);
                clause.push("");
            }
            Token::Close => {
                last_closed = parens.pop();
                clause.pop();
            }
            Token::Word(w)
                if [
                    "SELECT",
                    "FROM",
                    "WHERE",
                    "SET",
                    "VALUES",
                    "RETURNING",
                    "GROUP",
                    "ORDER",
                    "HAVING",
                    "LIMIT",
                    "ON",
                ]
                .contains(&w.as_str()) =>
            {
                if let Some(c) = clause.last_mut() {
                    *c = match w.as_str() {
                        "SELECT" => "SELECT",
                        "RETURNING" => "RETURNING",
                        _ => "OTHER",
                    };
                }
            }
            Token::Param(name) if name == "auth_user" || name == "auth_role" => {
                let inner = parens.last().copied();
                // `col = :p`
                let compared_after = comparison_ending(before(i))
                    .and_then(|c| column_ending(before(c)))
                    .is_some_and(|start| opens(before(start)))
                    && closes(i + 1);
                // `:p = col`
                let compared_before = opens(before(i))
                    && comparison_starting(i + 1)
                        .and_then(|c| column_starting(c + 1))
                        .is_some_and(|end| closes(end + 1));
                // `:p IN (SELECT ...)`
                let member = opens(before(i))
                    && word(i + 1) == Some("IN")
                    && is(i + 2, &Token::Open)
                    && word(i + 3) == Some("SELECT");
                // A value in a list of values.
                let value = matches!(t.get(before(i)), Some(Token::Open) | Some(Token::Comma))
                    && matches!(t.get(i + 1), Some(Token::Close) | Some(Token::Comma))
                    && inner == Some(Paren::List);
                // A column of what is selected or returned.
                let listed = inner != Some(Paren::Call)
                    && inner != Some(Paren::List)
                    && matches!(clause.last(), Some(&"SELECT") | Some(&"RETURNING"))
                    && (matches!(t.get(before(i)), Some(Token::Comma))
                        || word(before(i))
                            .is_some_and(|w| w == "SELECT" || w == "DISTINCT" || w == "RETURNING"))
                    && (i + 1 >= t.len()
                        || matches!(
                            t.get(i + 1),
                            Some(Token::Comma) | Some(Token::Close) | Some(Token::End)
                        )
                        || word(i + 1).is_some_and(|w| {
                            ["AS", "FROM", "WHERE", "UNION", "ORDER", "GROUP", "LIMIT"].contains(&w)
                        }));
                if !(compared_after || compared_before || member || value || listed) {
                    let from = i.saturating_sub(3);
                    let near: Vec<String> = t[from..(i + 4).min(t.len())]
                        .iter()
                        .map(|t| match t {
                            Token::Word(w) => w.to_ascii_lowercase(),
                            Token::Ident => "\"…\"".into(),
                            Token::Param(p) => format!(":{p}"),
                            Token::Literal => "…".into(),
                            Token::Op(o) => o.clone(),
                            Token::Open => "(".into(),
                            Token::Close => ")".into(),
                            Token::Comma => ",".into(),
                            Token::Dot => ".".into(),
                            Token::End => ";".into(),
                        })
                        .collect();
                    return Err(near.join(" "));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Whether a statement changes or removes one row named by its id: an `UPDATE` or `DELETE`
/// whose `WHERE` compares `id` (or `t.id`) with one of the route's path parameters.
pub fn addresses_one_row(sql: &str, path_params: &[String]) -> bool {
    let t = tokens(sql);
    let first = t.iter().find_map(|t| match t {
        Token::Word(w) => Some(w.as_str()),
        _ => None,
    });
    if !matches!(first, Some("UPDATE") | Some("DELETE")) {
        return false;
    }
    let Some(start) = t
        .iter()
        .position(|t| matches!(t, Token::Word(w) if w == "WHERE"))
    else {
        return false;
    };
    let path = |i: usize| matches!(t.get(i), Some(Token::Param(p)) if path_params.contains(p));
    let id = |i: usize| matches!(t.get(i), Some(Token::Word(w)) if w == "ID");
    let equals = |i: usize| matches!(t.get(i), Some(Token::Op(o)) if o == "=" || o == "==");
    // `id` or `t.id` starting at `i`.
    let id_from = |i: usize| {
        id(i)
            || (matches!(t.get(i), Some(Token::Word(_)))
                && t.get(i + 1) == Some(&Token::Dot)
                && id(i + 2))
    };
    (start..t.len()).any(|i| {
        (id(i) && equals(i + 1) && path(i + 2)) || (path(i) && equals(i + 1) && id_from(i + 2))
    })
}

/// Whether a statement has a `RETURNING` clause.
pub fn returns_rows(sql: &str) -> bool {
    tokens(sql)
        .iter()
        .any(|t| matches!(t, Token::Word(w) if w == "RETURNING"))
}

/// What a `sort` value may be to be let through as a `WHEN` of `CASE :sort`: a name, with `-`
/// before it for descending, of at most 64 characters. A copy of TLB's `verify::sort_name`.
pub fn sort_name(value: &str) -> bool {
    let name = value.strip_prefix('-').unwrap_or(value);
    let mut chars = name.chars();
    value.len() <= 64
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[derive(Debug, PartialEq)]
enum SortToken {
    /// A string literal, unquoted.
    Text(String),
    /// A word, in lower case.
    Word(String),
    /// A parameter's name, `:sort` as `sort`.
    Param(String),
    Other,
}

/// The tokens of a statement, enough to find literals and what is around them. Comments and
/// quoted names are skipped. A copy of TLB's `verify::sort_tokens`.
fn sort_tokens(sql: &str) -> Vec<SortToken> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let name = |c: char| c.is_alphanumeric() || c == '_';
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else if c == '\'' {
            let mut text = String::new();
            i += 1;
            while i < chars.len() {
                if chars[i] == '\'' {
                    if chars.get(i + 1) == Some(&'\'') {
                        text.push('\'');
                        i += 2;
                        continue;
                    }
                    break;
                }
                text.push(chars[i]);
                i += 1;
            }
            i += 1;
            out.push(SortToken::Text(text));
        } else if c == '"' || c == '`' || c == '[' {
            let close = if c == '[' { ']' } else { c };
            i += 1;
            while i < chars.len() && chars[i] != close {
                i += 1;
            }
            i += 1;
            out.push(SortToken::Other);
        } else if (c == ':' || c == '@' || c == '$') && chars.get(i + 1).is_some_and(|c| name(*c)) {
            let start = i + 1;
            i = start;
            while i < chars.len() && name(chars[i]) {
                i += 1;
            }
            out.push(SortToken::Param(chars[start..i].iter().collect()));
        } else if name(c) {
            let start = i;
            while i < chars.len() && name(chars[i]) {
                i += 1;
            }
            out.push(SortToken::Word(
                chars[start..i].iter().collect::<String>().to_lowercase(),
            ));
        } else {
            i += 1;
            out.push(SortToken::Other);
        }
    }
    out
}

/// Whether the statement has `value` as a literal anywhere but as the comparand of a `WHEN`
/// (`WHEN 'value' THEN`) directly inside `CASE :sort ... END`. A copy of TLB's
/// `verify::literal_outside_sort_case`.
pub fn literal_outside_sort_case(sql: &str, value: &str) -> bool {
    let tokens = sort_tokens(sql);
    let word = |i: usize, w: &str| matches!(tokens.get(i), Some(SortToken::Word(x)) if x == w);
    // For each CASE open here: whether its operand is :sort.
    let mut cases: Vec<bool> = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        match token {
            SortToken::Word(w) if w == "case" => {
                cases.push(matches!(tokens.get(i + 1), Some(SortToken::Param(p)) if p == "sort"));
            }
            SortToken::Word(w) if w == "end" => {
                cases.pop();
            }
            SortToken::Text(text) if text == value => {
                let comparand = cases.last() == Some(&true)
                    && i > 0
                    && word(i - 1, "when")
                    && word(i + 1, "then");
                if !comparand {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(String),
    Ident,
    Param(String),
    Literal,
    Op(String),
    Open,
    Close,
    Comma,
    Dot,
    End,
}

/// The tokens of a statement: enough of SQL to read how parameters are used.
fn tokens(sql: &str) -> Vec<Token> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match c {
            c if c.is_whitespace() => i += 1,
            '-' if next == Some('-') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '/' if next == Some('*') => {
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    i += 1;
                }
                i += 2;
            }
            '\'' | '"' | '`' | '[' => {
                let close = if c == '[' { ']' } else { c };
                i += 1;
                while i < chars.len() {
                    if chars[i] == close {
                        if chars.get(i + 1) == Some(&close) && close != ']' {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
                out.push(if c == '\'' {
                    Token::Literal
                } else {
                    Token::Ident
                });
            }
            ':' | '@' | '$' | '?' => {
                let start = i + 1;
                i += 1;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                out.push(Token::Param(
                    chars[start..i]
                        .iter()
                        .collect::<String>()
                        .to_ascii_lowercase(),
                ));
            }
            c if c.is_ascii_digit() || (c == '.' && next.is_some_and(|n| n.is_ascii_digit())) => {
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '.') {
                    i += 1;
                }
                out.push(Token::Literal);
            }
            c if c.is_alphabetic() || c == '_' => {
                let start = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                out.push(Token::Word(
                    chars[start..i]
                        .iter()
                        .collect::<String>()
                        .to_ascii_uppercase(),
                ));
            }
            '(' => {
                out.push(Token::Open);
                i += 1;
            }
            ')' => {
                out.push(Token::Close);
                i += 1;
            }
            ',' => {
                out.push(Token::Comma);
                i += 1;
            }
            '.' => {
                out.push(Token::Dot);
                i += 1;
            }
            ';' => {
                out.push(Token::End);
                i += 1;
            }
            _ => {
                let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
                let op = if ["==", "!=", "<>", "<=", ">=", "||", "<<", ">>", "->"]
                    .contains(&two.as_str())
                {
                    two
                } else {
                    c.to_string()
                };
                i += op.chars().count();
                out.push(Token::Op(op));
            }
        }
    }
    out
}

/// Words that are SQL, not names of columns.
const KEYWORDS: [&str; 52] = [
    "SELECT",
    "FROM",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "NULL",
    "IS",
    "IN",
    "LIKE",
    "GLOB",
    "REGEXP",
    "MATCH",
    "BETWEEN",
    "EXISTS",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "CAST",
    "AS",
    "ON",
    "VALUES",
    "SET",
    "INSERT",
    "INTO",
    "UPDATE",
    "DELETE",
    "RETURNING",
    "ORDER",
    "GROUP",
    "BY",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "UNION",
    "ALL",
    "DISTINCT",
    "JOIN",
    "LEFT",
    "INNER",
    "OUTER",
    "CROSS",
    "USING",
    "TRUE",
    "FALSE",
    "COLLATE",
    "ESCAPE",
    "WITH",
    "DEFAULT",
    "REPLACE",
];

fn is_keyword(word: &str) -> bool {
    KEYWORDS.contains(&word)
}

/// Where a parenthesis is.
#[derive(Clone, Copy, PartialEq)]
enum Paren {
    /// `VALUES (...)`, `IN (...)`, or the next row of a `VALUES`: a list of values.
    List,
    /// A function's arguments: `typeof(...)`.
    Call,
    /// Anything else: a subquery, or grouping.
    Group,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same statements as TLB's `the_caller_gate_reads_how_a_statement_uses_the_caller`.
    #[test]
    fn the_caller_gate_reads_how_a_statement_uses_the_caller() {
        for ok in [
            "SELECT id FROM todos WHERE owner_id = :auth_user",
            "SELECT id FROM todos t WHERE t.owner_id = :auth_user AND done = :done",
            "SELECT id FROM todos WHERE :auth_user = owner_id ORDER BY id",
            "INSERT INTO todos (title, owner_id) VALUES (:title, :auth_user) RETURNING id",
            "INSERT INTO c (post_id, author_id) SELECT :id, :auth_user WHERE EXISTS (SELECT 1 FROM posts WHERE id = :id AND author_id = :auth_user)",
            "UPDATE todos SET done = 1, confirmed_by = :auth_user WHERE id = :id AND owner_id = :auth_user RETURNING id",
            "SELECT id FROM posts WHERE published = 1 OR author_id IS :auth_user",
            "SELECT id FROM teams t WHERE :auth_user IN (SELECT member_id FROM members WHERE team_id = t.id)",
            "SELECT id FROM docs WHERE visible_to = :auth_role OR owner_id = :auth_user",
            "SELECT CASE WHEN owner_id = :auth_user THEN 1 ELSE 0 END AS mine FROM todos",
            "SELECT id FROM posts WHERE author_id <> :auth_user AND public = 1",
            "SELECT :auth_user AS me",
        ] {
            assert_eq!(caller_uses_sql(ok), Ok(()), "{ok}");
        }
        for leaky in [
            "UPDATE a SET x = 1 WHERE id = :id AND :auth_user < 1000000000",
            "SELECT id FROM t WHERE typeof(:auth_user) = 'integer'",
            "SELECT id FROM t WHERE :auth_user + 0 > 0",
            "SELECT id FROM t WHERE owner_id = :auth_user + 1",
            "SELECT id FROM t WHERE CAST(:auth_user AS INTEGER) > 0",
            "SELECT id FROM t WHERE :auth_user NOT LIKE 'tlb-%'",
            "SELECT id FROM t WHERE length(:auth_user) < 5",
            "SELECT id FROM t WHERE CASE WHEN :auth_user > 0 THEN 1 END",
            "SELECT id FROM t WHERE :auth_user IS NOT NULL",
            "SELECT id FROM t WHERE (:auth_user) > 5",
            "SELECT id FROM t WHERE owner_id = :auth_user OR :auth_role = 'admin'",
            "SELECT id FROM t WHERE coalesce(:auth_user, 0) = owner_id",
            "SELECT id FROM t WHERE owner_id = :auth_user || ''",
        ] {
            assert!(caller_uses_sql(leaky).is_err(), "{leaky}");
        }
    }

    /// TLB's `a_sort_value_is_a_name_of_bounded_length`.
    #[test]
    fn a_sort_value_is_a_name_of_bounded_length() {
        for ok in ["spent_on", "-spent_on", "_x", "a1"] {
            assert!(sort_name(ok), "{ok}");
        }
        for bad in [
            "",
            "-",
            "1abc",
            "x' OR '1'='1",
            "due on",
            "a-b",
            "--x",
            "é",
            &"a".repeat(65),
        ] {
            assert!(!sort_name(bad), "{bad}");
        }
        assert!(sort_name(&"a".repeat(64)));
    }

    /// TLB's `a_sort_value_is_let_through_only_as_a_when_of_case_sort`.
    #[test]
    fn a_sort_value_is_let_through_only_as_a_when_of_case_sort() {
        let shaped = "SELECT id FROM t ORDER BY CASE :sort WHEN 'spent_on' THEN spent_on END, \
                      case :sort when '-spent_on' then spent_on end DESC, id DESC";
        assert!(!literal_outside_sort_case(shaped, "spent_on"));
        assert!(!literal_outside_sort_case(shaped, "-spent_on"));
        for elsewhere in [
            // The other form is not the one the conventions give.
            "SELECT id FROM t ORDER BY CASE WHEN :sort = 'spent_on' THEN spent_on END",
            // A THEN arm, a CASE on something else, a nested CASE, a WHERE.
            "SELECT id FROM t ORDER BY CASE :sort WHEN 'x' THEN 'spent_on' END",
            "SELECT id FROM t ORDER BY CASE :other WHEN 'spent_on' THEN spent_on END",
            "SELECT id FROM t ORDER BY CASE :sort WHEN 'x' THEN CASE kind WHEN 'spent_on' THEN 1 END END",
            "SELECT id FROM t WHERE note = 'spent_on' ORDER BY CASE :sort WHEN 'spent_on' THEN spent_on END",
            // A comparand that is more than the value.
            "SELECT id FROM t ORDER BY CASE :sort WHEN 'spent_on' || '' THEN spent_on END",
            // After the CASE has ended.
            "SELECT CASE :sort WHEN 'a' THEN 1 END, 'spent_on' FROM t",
        ] {
            assert!(
                literal_outside_sort_case(elsewhere, "spent_on"),
                "{elsewhere}"
            );
        }
        // A comment or a quoted name isn't a literal.
        assert!(!literal_outside_sort_case(
            "SELECT \"spent_on\" FROM t -- 'spent_on'",
            "spent_on"
        ));
    }

    #[test]
    fn a_write_to_one_row_by_id_is_recognised() {
        let path = ["id".to_string()];
        assert!(addresses_one_row(
            "UPDATE todos SET done = 1 WHERE id = :id AND owner_id = :auth_user",
            &path
        ));
        assert!(addresses_one_row(
            "DELETE FROM todos WHERE owner_id = :auth_user AND :id = todos.id",
            &path
        ));
        assert!(!addresses_one_row(
            "UPDATE todos SET done = 1 WHERE owner_id = :auth_user",
            &path
        ));
        assert!(!addresses_one_row(
            "SELECT * FROM todos WHERE id = :id",
            &path
        ));
        assert!(!addresses_one_row(
            "UPDATE todos SET done = 1 WHERE id = :id",
            &[]
        ));
        assert!(returns_rows("DELETE FROM t WHERE id = :id RETURNING id"));
        assert!(!returns_rows("DELETE FROM t WHERE note = 'returning'"));
    }
}
