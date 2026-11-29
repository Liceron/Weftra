//! SQL read-only gate and DSN checks (port of the hand-written tokenizer in the Python
//! `sql.py`; deliberately *not* a regex over the raw text).
//!
//! A query passes only if, under every plausible lexer interpretation of the dialect
//! (backslash escapes, nested comments, backtick identifiers, dollar quoting, `#` comments):
//! it is exactly one statement, starts with a read keyword, contains no write keyword outside
//! literals/comments, has no executable comments, no unterminated literal, and calls only
//! functions on the per-dialect allow-list (so `pg_sleep`, `lo_*`, `dblink*` and user-defined
//! functions cannot run). The database additionally enforces read-only mode
//! (`BEGIN READ ONLY` / `START TRANSACTION READ ONLY`).

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;

use crate::error::{ConnectorError, Result};

/// Default row cap.
pub const DEFAULT_MAX_ROWS: i64 = 500;
/// Hard row cap.
pub const HARD_MAX_ROWS: i64 = 5000;

/// SQL dialect used to pick lexer guesses and the function allow-list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// Unknown dialect: every lexer combination is tried.
    Generic,
    /// PostgreSQL.
    Postgres,
    /// MySQL / MariaDB.
    Mysql,
}

fn words(text: &str) -> HashSet<&str> {
    text.split_whitespace().collect()
}

const COMMON_FUNCTIONS: &str = "
    abs ceil ceiling floor round trunc truncate sign sqrt cbrt power pow exp ln log log10 mod div
    pi random greatest least coalesce nullif cast convert
    count sum avg min max stddev stddev_pop stddev_samp variance var_pop var_samp bool_and bool_or
    every array_agg string_agg json_agg jsonb_agg json_object_agg jsonb_object_agg group_concat
    row_number rank dense_rank percent_rank cume_dist ntile lag lead first_value last_value
    nth_value percentile_cont percentile_disc mode
    lower upper length char_length character_length octet_length bit_length concat concat_ws
    substr substring left right trim ltrim rtrim btrim lpad rpad replace repeat reverse position
    strpos initcap overlay translate split_part format ascii chr md5 starts_with
    regexp_replace regexp_match regexp_matches regexp_split_to_array regexp_like
    to_char to_number to_date to_timestamp date_trunc date_part extract age
    now current_date current_time current_timestamp localtime localtimestamp make_date make_time
    make_interval date_format datediff dateadd date_add date_sub timestampdiff curdate curtime
    year month day hour minute second dayofweek dayofmonth dayofyear weekday
    json_extract json_unquote json_array json_object json_length json_valid json_keys json_type
    json_build_object jsonb_build_object json_build_array jsonb_build_array json_typeof
    jsonb_typeof json_array_length jsonb_array_length json_extract_path jsonb_extract_path
    json_extract_path_text jsonb_extract_path_text jsonb_pretty to_json to_jsonb
    array_length array_to_string string_to_array array_position array_cat array_append
    array_prepend cardinality unnest generate_series
    ifnull isnull if
    int integer bigint smallint numeric decimal real double float char varchar text date time
    timestamp timestamptz interval boolean bool bytea json jsonb uuid signed unsigned binary
    datetime";

const POSTGRES_FUNCTIONS: &str = "
    pg_typeof version current_schema current_database current_user session_user
    pg_get_viewdef pg_table_size pg_relation_size pg_size_pretty gen_random_uuid
    jsonb_array_elements jsonb_each jsonb_object_keys json_array_elements json_each
    json_object_keys jsonb_path_exists jsonb_path_query jsonb_set jsonb_strip_nulls
    to_tsvector to_tsquery plainto_tsquery ts_rank ts_headline array_remove array_replace
    array_dims array_upper array_lower bit_and bit_or bit_xor
    jsonb_array_elements_text json_array_elements_text jsonb_each_text json_each_text
    row_to_json array_to_json jsonb_insert jsonb_path_query_first jsonb_path_query_array
    jsonb_path_match jsonb_populate_record json_populate_record jsonb_populate_recordset
    json_populate_recordset jsonb_to_record json_to_record jsonb_to_recordset
    json_to_recordset jsonb_object jsonb_exists jsonb_typeof json_strip_nulls
    width_bucket sin cos tan asin acos atan atan2 sinh cosh tanh degrees radians cot
    gcd lcm scale trim_scale min_scale factorial sqrt
    corr covar_pop covar_samp regr_slope regr_intercept regr_count regr_r2 regr_avgx
    regr_avgy regr_sxx regr_syy regr_sxy
    make_timestamp make_timestamptz date_bin timezone clock_timestamp statement_timestamp
    transaction_timestamp timeofday isfinite justify_days justify_hours justify_interval
    encode decode sha224 sha256 sha384 sha512 to_hex quote_literal quote_ident
    quote_nullable convert_from convert_to
    regexp_count regexp_substr regexp_instr
    int4range int8range numrange tsrange tstzrange daterange isempty lower_inc upper_inc
    lower_inf upper_inf range_merge
    bit_length array_fill array_ndims array_positions string_to_table";

const MYSQL_FUNCTIONS: &str = "
    database schema user current_user session_user version found_rows row_count
    uuid uuid_short sha1 sha2 hex unhex from_unixtime unix_timestamp str_to_date
    date_format time_format timediff addtime subtime last_day dayname monthname
    quarter week yearweek json_contains json_search json_table find_in_set field elt
    locate instr lcase ucase mid space strcmp soundex format_bytes
    substring_index json_arrayagg json_objectagg adddate subdate to_days from_days
    time_to_sec sec_to_time timestampadd period_diff period_add utc_timestamp utc_date
    utc_time sysdate bit_and bit_or bit_xor any_value json_merge_patch
    json_merge_preserve json_overlaps
    json_contains_path json_depth json_insert json_set json_replace json_remove json_quote
    json_pretty json_value json_storage_size sin cos tan asin acos atan atan2 degrees
    radians cot crc32 conv bin oct makedate maketime get_format convert_tz to_seconds
    date timestamp time dayofweek microsecond extract_value regexp_instr regexp_substr
    bit_count char_length ord reverse export_set make_set weight_string";

/// Reserved words that can never name a function, so "(" after them is plain grammar.
const NON_FUNCTION_WORDS: &str = "
    in exists values any all some not and or on using select from where union intersect except
    limit offset having when then else case end between distinct table array row window order
    fetch as with recursive lateral left right";
/// Keywords that are legal function names in some dialect: grammar only at checked positions.
const POSITIONAL_WORDS: &str = "filter over group by to is escape like ilike join";
const JOIN_MODIFIERS: &str = "inner left right full cross natural outer";
const EXTRA_OPERATOR_WORDS: &str = "by group partition filter over within to is escape like ilike join similar overlaps inner outer cross natural full";

struct Lists {
    generic: HashSet<&'static str>,
    postgres: HashSet<&'static str>,
    mysql: HashSet<&'static str>,
    non_function: HashSet<&'static str>,
    positional: HashSet<&'static str>,
    join_modifiers: HashSet<&'static str>,
    operator_words: HashSet<&'static str>,
}

fn lists() -> &'static Lists {
    static L: OnceLock<Lists> = OnceLock::new();
    L.get_or_init(|| {
        let generic = words(COMMON_FUNCTIONS);
        let mut postgres = generic.clone();
        postgres.extend(words(POSTGRES_FUNCTIONS));
        let mut mysql = generic.clone();
        mysql.extend(words(MYSQL_FUNCTIONS));
        let non_function = words(NON_FUNCTION_WORDS);
        let mut operator_words = non_function.clone();
        operator_words.extend(words(EXTRA_OPERATOR_WORDS));
        Lists { generic, postgres, mysql, non_function, positional: words(POSITIONAL_WORDS), join_modifiers: words(JOIN_MODIFIERS), operator_words }
    })
}

/// The read-only function allow-list of a dialect.
pub fn read_function_allowlist(d: Dialect) -> &'static HashSet<&'static str> {
    let l = lists();
    match d {
        Dialect::Generic => &l.generic,
        Dialect::Postgres => &l.postgres,
        Dialect::Mysql => &l.mysql,
    }
}

fn is_e_string(sql: &[char], quote_at: usize) -> bool {
    if quote_at < 1 || !matches!(sql[quote_at - 1], 'e' | 'E') {
        return false;
    }
    quote_at < 2 || !(sql[quote_at - 2].is_alphanumeric() || matches!(sql[quote_at - 2], '_' | '$'))
}

fn starts_with_at(sql: &[char], at: usize, pat: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    sql.len() >= at + p.len() && sql[at..at + p.len()] == p[..]
}

fn find_from(sql: &[char], from: usize, pat: &[char]) -> Option<usize> {
    if pat.is_empty() || sql.len() < pat.len() {
        return None;
    }
    (from..=sql.len() - pat.len()).find(|&i| sql[i..i + pat.len()] == pat[..])
}

/// `$tag$` at `at`: returns the full delimiter (including both `$`).
fn dollar_tag(sql: &[char], at: usize) -> Option<Vec<char>> {
    let mut j = at + 1;
    if j < sql.len() && (sql[j].is_ascii_alphabetic() || sql[j] == '_') {
        j += 1;
        while j < sql.len() && (sql[j].is_ascii_alphanumeric() || sql[j] == '_') {
            j += 1;
        }
    }
    (j < sql.len() && sql[j] == '$').then(|| sql[at..=j].to_vec())
}

#[derive(Clone, Copy)]
struct Lex {
    backslash: bool,
    nested: bool,
    backtick: bool,
    dollar: bool,
    hash_comment: bool,
}

/// Copy of `sql` with literals emptied and comments blanked under one lexer guess.
fn mask(sql: &str, lex: Lex) -> Result<String> {
    let s: Vec<char> = sql.chars().collect();
    let n = s.len();
    let mut out = String::new();
    let mut last: Option<char> = None;
    let push = |out: &mut String, piece: &str, last: &mut Option<char>| {
        out.push_str(piece);
        *last = piece.chars().last();
    };
    let mut i = 0;
    while i < n {
        let c = s[i];
        let nxt = s.get(i + 1).copied();
        if (c == '-' && nxt == Some('-')) || (c == '#' && lex.hash_comment) {
            i = s[i..].iter().position(|&x| x == '\n').map_or(n, |p| i + p);
            push(&mut out, " ", &mut last);
        } else if c == '/' && nxt == Some('*') {
            if starts_with_at(&s, i, "/*!") || starts_with_at(&s, i, "/*M!") {
                return Err(ConnectorError::invalid_params("executable SQL comments are not allowed"));
            }
            let (mut depth, mut j) = (1, i + 2);
            while depth > 0 {
                if j >= n {
                    return Err(ConnectorError::invalid_params("unterminated SQL comment"));
                }
                if lex.nested && starts_with_at(&s, j, "/*") {
                    depth += 1;
                    j += 2;
                } else if starts_with_at(&s, j, "*/") {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            i = j;
            push(&mut out, " ", &mut last);
        } else if c == '\'' || c == '"' || (c == '`' && lex.backtick) {
            let escapes = (lex.backslash && c != '"') || (c == '\'' && is_e_string(&s, i));
            i += 1;
            loop {
                if i >= n {
                    return Err(ConnectorError::invalid_params("unterminated SQL literal or identifier"));
                }
                if escapes && s[i] == '\\' {
                    i += 2;
                } else if s[i] == c {
                    if s.get(i + 1) == Some(&c) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            let pair: String = [c, c].iter().collect();
            push(&mut out, &pair, &mut last);
        } else if c == '$' && lex.dollar && !last.is_some_and(|l| l.is_alphanumeric() || l == '_' || l == '$') {
            match dollar_tag(&s, i) {
                None => {
                    push(&mut out, "$", &mut last);
                    i += 1;
                }
                Some(tag) => {
                    let end = find_from(&s, i + tag.len(), &tag).ok_or_else(|| ConnectorError::invalid_params("unterminated dollar-quoted string"))?;
                    i = end + tag.len();
                    push(&mut out, "''", &mut last);
                }
            }
        } else {
            let mut buf = [0u8; 4];
            push(&mut out, c.encode_utf8(&mut buf), &mut last);
            i += 1;
        }
    }
    Ok(out)
}

fn masked_variants(sql: &str, d: Dialect) -> Result<Vec<String>> {
    const BOTH: [bool; 2] = [false, true];
    type Opts = (&'static [bool], &'static [bool], &'static [bool], &'static [bool], &'static [bool]);
    let (bs, ne, bt, dl, hc): Opts = match d {
        Dialect::Generic => (&BOTH, &BOTH, &BOTH, &BOTH, &BOTH),
        Dialect::Postgres => (&BOTH, &[true], &[false], &[true], &[false]),
        Dialect::Mysql => (&BOTH, &[false], &[true], &[false], &[true]),
    };
    let mut out = Vec::new();
    for &backslash in bs {
        for &nested in ne {
            for &backtick in bt {
                for &dollar in dl {
                    for &hash_comment in hc {
                        out.push(mask(sql, Lex { backslash, nested, backtick, dollar, hash_comment })?);
                    }
                }
            }
        }
    }
    Ok(out)
}

fn single_statement(masked: &str) -> Result<String> {
    let body = masked.trim().trim_end_matches(';').trim().to_string();
    if body.is_empty() || body.contains(';') {
        return Err(ConnectorError::invalid_params("exactly one SQL statement is allowed"));
    }
    Ok(body)
}

fn read_start() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^\s*\(?\s*(select|with|show|explain|values|table)\b").expect("static"))
}

fn write_words() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)\b(insert|update|delete|drop|alter|create|truncate|grant|revoke|merge|copy|into|lock|vacuum|reindex)\b").expect("static"))
}

fn has_write_word(body: &str) -> bool {
    write_words().captures_iter(body).any(|c| {
        let m = c.get(0).expect("match");
        // `truncate(?!\s*\()`: the function TRUNCATE(x) is not the statement
        !(m.as_str().eq_ignore_ascii_case("truncate") && body[m.end()..].trim_start().starts_with('('))
    })
}

fn call_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        let name = r#"(?:[^\W\d][\w$]*|""|``)"#;
        Regex::new(&format!(r"({name}(?:\s*\.\s*{name})*)\s*\(")).expect("static")
    })
}

fn prev_word(body: &str, end: usize) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    let re = R.get_or_init(|| Regex::new(r"([\w$]+)\s*$").expect("static"));
    re.captures(&body[..end]).map(|c| c[1].to_lowercase()).unwrap_or_default()
}

fn ends_operand(body: &str, end: usize) -> bool {
    let before = body[..end].trim_end();
    let Some(last) = before.chars().last() else { return false };
    if matches!(last, ')' | '\'' | '"' | '`') {
        return true;
    }
    let w = prev_word(body, end);
    !w.is_empty() && !lists().operator_words.contains(w.as_str())
}

fn closes_call(body: &str, end: usize) -> bool {
    let before = body[..end].trim_end();
    if !before.ends_with(')') {
        return false;
    }
    let mut depth = 0i32;
    for (i, ch) in before.char_indices().rev() {
        if ch == ')' {
            depth += 1;
        } else if ch == '(' {
            depth -= 1;
            if depth == 0 {
                let name = prev_word(body, i);
                return !name.is_empty() && (!lists().operator_words.contains(name.as_str()) || name == "filter" || name == "group");
            }
        }
    }
    false
}

fn keyword_is_grammar(word: &str, body: &str, start: usize) -> bool {
    if word == "filter" || word == "over" {
        return closes_call(body, start);
    }
    let prev = prev_word(body, start);
    match word {
        "group" => prev == "within",
        "to" => prev == "similar",
        "by" => matches!(prev.as_str(), "partition" | "order" | "group"),
        "join" => lists().join_modifiers.contains(prev.as_str()) || ends_operand(body, start),
        _ => ends_operand(body, start) || (matches!(word, "like" | "ilike") && prev == "not"),
    }
}

fn prev_ident(text: &str) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    let re = R.get_or_init(|| Regex::new(r"(\w+)\s*$").expect("static"));
    re.captures(text).map(|c| c[1].to_lowercase()).unwrap_or_default()
}

/// The first called function of the masked `body` that is not on the allow-list.
fn disallowed_function(body: &str, d: Dialect) -> Option<String> {
    let allowed = read_function_allowlist(d);
    let l = lists();
    for m in call_re().captures_iter(body) {
        let g = m.get(1).expect("group");
        let mut name: String = g.as_str().split_whitespace().collect::<String>().to_lowercase();
        if l.non_function.contains(name.as_str()) || (l.positional.contains(name.as_str()) && keyword_is_grammar(&name, body, g.start())) {
            continue;
        }
        let prev = prev_ident(&body[..g.start()]);
        if !name.contains('.') && matches!(prev.as_str(), "as" | "with" | "recursive") {
            continue;
        }
        if d == Dialect::Postgres {
            if let Some(rest) = name.strip_prefix("pg_catalog.") {
                name = rest.to_string();
            }
        }
        if !allowed.contains(name.as_str()) {
            return Some(if name.trim_matches(|c| c == '`' || c == '"').is_empty() { "quoted identifier".to_string() } else { name });
        }
    }
    None
}

/// Reject anything but one read-only statement; returns the original, unaltered SQL.
pub fn assert_single_read_statement(sql: &str, d: Dialect) -> Result<String> {
    for masked in masked_variants(sql, d)? {
        let body = single_statement(&masked)?;
        if !read_start().is_match(&body) || has_write_word(&body) {
            return Err(ConnectorError::invalid_params("query is not read-only; use the 'execute' operation"));
        }
        if let Some(bad) = disallowed_function(&body, d) {
            return Err(ConnectorError::invalid_params(format!(
                "query calls function '{bad}', which is not on the read-only allow-list and may have side effects; use the 'execute' operation (it requires approval)"
            )));
        }
    }
    Ok(sql.to_string())
}

/// Reject multi-statement SQL for writes; returns the original, unaltered SQL.
pub fn assert_single_statement(sql: &str, d: Dialect) -> Result<String> {
    for masked in masked_variants(sql, d)? {
        single_statement(&masked)?;
    }
    Ok(sql.to_string())
}

const DSN_HOST_KEYS: &[&str] = &["host", "hostaddr", "hosts", "server", "unix_socket", "socket", "service"];

/// The single TCP host of a database URL; multi-host, host overrides and socket forms refused.
pub fn dsn_host(dsn: &str) -> Result<String> {
    let bad = || ConnectorError::invalid_params("credential is not a database URL");
    let (_, rest) = dsn.split_once("://").ok_or_else(bad)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostinfo = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if hostinfo.contains(',') {
        return Err(ConnectorError::invalid_params("multi-host database URLs are not allowed"));
    }
    let url = url::Url::parse(dsn).map_err(|_| bad())?;
    if url.port() == Some(0) {
        return Err(bad());
    }
    if url.query_pairs().any(|(k, _)| DSN_HOST_KEYS.contains(&k.to_ascii_lowercase().as_str())) {
        return Err(ConnectorError::invalid_params("host overrides in the database URL query are not allowed"));
    }
    let host = url.host_str().ok_or_else(bad)?.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    if host.is_empty() {
        return Err(bad());
    }
    if host.contains('/') || host.contains('\\') || host.contains('%') {
        return Err(ConnectorError::invalid_params("unix-socket database hosts are not allowed"));
    }
    Ok(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_ok(sql: &str, d: Dialect) {
        assert_single_read_statement(sql, d).unwrap_or_else(|e| panic!("should pass: {sql}: {e}"));
    }
    fn read_bad(sql: &str, d: Dialect) {
        assert!(assert_single_read_statement(sql, d).is_err(), "should be refused: {sql}");
    }

    #[test]
    fn plain_reads_pass() {
        for d in [Dialect::Generic, Dialect::Postgres, Dialect::Mysql] {
            read_ok("SELECT 1", d);
            read_ok("select a, count(*) from t where b in (1,2) group by a order by 2 desc limit 5;", d);
            read_ok("WITH x AS (SELECT 1 AS a) SELECT a FROM x", d);
            read_ok("(select 1) union (select 2)", d);
            read_ok("SELECT 'DROP TABLE t; --' AS s", d);
            read_ok("SELECT \"update\" FROM t", d);
            read_ok("select truncate(1.5, 0)", d);
            read_ok("SELECT coalesce(a, 0), lower(b), now() FROM t", d);
            read_ok("SELECT sum(x) FILTER (WHERE y > 1) FROM t", d);
            read_ok("SELECT row_number() OVER (PARTITION BY a ORDER BY b) FROM t", d);
            read_ok("EXPLAIN SELECT 1", d);
            read_ok("SHOW server_version", d);
            read_ok("VALUES (1), (2)", d);
        }
        read_ok("SELECT $$; DROP TABLE x$$", Dialect::Postgres);
        read_ok("SELECT E'it\\'s' ", Dialect::Postgres);
        read_ok("SELECT * FROM a JOIN b ON a.id = b.id", Dialect::Postgres);
        read_ok("SELECT x FROM t WHERE a LIKE 'x%' AND b NOT LIKE 'y%'", Dialect::Mysql);
        read_ok("SELECT `col` FROM `t` # trailing comment", Dialect::Mysql);
        read_ok("SELECT 1 /* block */ -- line\n", Dialect::Generic);
    }

    #[test]
    fn writes_and_multi_statements_are_refused() {
        for d in [Dialect::Generic, Dialect::Postgres, Dialect::Mysql] {
            for q in [
                "INSERT INTO t VALUES (1)",
                "UPDATE t SET a = 1",
                "DELETE FROM t",
                "DROP TABLE t",
                "TRUNCATE t",
                "CREATE TABLE x(a int)",
                "SELECT 1; SELECT 2",
                "SELECT 1; DROP TABLE t",
                "SELECT * INTO newt FROM t",
                "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
                "COPY t TO '/tmp/x'",
                "GRANT ALL ON t TO u",
                "LOCK TABLE t",
                "VACUUM",
                "",
                "   ;  ",
                "SELECT 1 /*! DROP TABLE t */",
                "SELECT 'unterminated",
                "SELECT 1 /* unterminated",
                "CALL do_it()",
            ] {
                read_bad(q, d);
            }
        }
        read_bad("SELECT $a$ unterminated", Dialect::Postgres);
        read_bad("SELECT 1 /*M! DROP */", Dialect::Mysql);
    }

    #[test]
    fn lexer_disagreements_cannot_smuggle_a_second_statement() {
        // MySQL treats \' as an escape, standard SQL does not: both readings must be single statements
        read_bad("SELECT '\\'; DROP TABLE t; --'", Dialect::Mysql);
        read_bad("SELECT '\\'; DROP TABLE t; --'", Dialect::Generic);
        // nested vs non-nested comments
        read_bad("SELECT 1 /* a /* b */ ; DROP TABLE t; /* c */ */", Dialect::Generic);
        // `#` comment is a comment in MySQL only
        read_bad("SELECT 1 # x\n; DROP TABLE t", Dialect::Mysql);
        // dollar quote vs no dollar quote
        read_bad("SELECT $x$ ; $x$; DROP TABLE t", Dialect::Postgres);
    }

    #[test]
    fn side_effecting_functions_are_not_on_the_allow_list() {
        for q in [
            "SELECT pg_sleep(10)",
            "SELECT lo_import('/etc/passwd')",
            "SELECT dblink_exec('x', 'DROP TABLE t')",
            "SELECT my_udf(1)",
            "SELECT pg_catalog.pg_read_file('/etc/passwd')",
            "SELECT nextval('s')",
            "SELECT set_config('a', 'b', false)",
            "SELECT \"\"(1)",
            "SELECT schema_name.func(1)",
            "SELECT 1 WHERE EXISTS (SELECT pg_terminate_backend(1))",
        ] {
            read_bad(q, Dialect::Postgres);
        }
        read_bad("SELECT sleep(10)", Dialect::Mysql);
        read_bad("SELECT load_file('/etc/passwd')", Dialect::Mysql);
        read_bad("SELECT benchmark(1000000, md5('a'))", Dialect::Mysql);
        // allow-listed per dialect only
        read_ok("SELECT pg_typeof(1)", Dialect::Postgres);
        read_ok("SELECT pg_catalog.pg_typeof(1)", Dialect::Postgres);
        read_bad("SELECT pg_typeof(1)", Dialect::Mysql);
        read_ok("SELECT sha2('a', 256)", Dialect::Mysql);
        read_bad("SELECT sha2('a', 256)", Dialect::Postgres);
        // a function named like a keyword is still checked when it is not at a grammar position
        read_bad("SELECT filter(1)", Dialect::Postgres);
        read_bad("SELECT over(1)", Dialect::Postgres);
    }

    #[test]
    fn single_statement_for_writes() {
        assert_single_statement("UPDATE t SET a = 1 WHERE b = ';'", Dialect::Postgres).unwrap();
        assert_single_statement("INSERT INTO t VALUES (1);", Dialect::Mysql).unwrap();
        assert!(assert_single_statement("UPDATE t SET a = 1; DROP TABLE t", Dialect::Postgres).is_err());
        assert!(assert_single_statement("", Dialect::Generic).is_err());
        assert!(assert_single_statement("DELETE FROM t WHERE x = 'oops", Dialect::Generic).is_err());
    }

    #[test]
    fn dsn_host_rules() {
        assert_eq!(dsn_host("postgres://u:p@Db.Example.com:5432/app?sslmode=require").unwrap(), "db.example.com");
        assert_eq!(dsn_host("postgresql://u@[2001:db8::1]:5432/app").unwrap(), "2001:db8::1");
        for bad in [
            "postgres://u:p@h1,h2/app",
            "postgres://u:p@h/app?host=evil",
            "postgres://u:p@h/app?HOSTADDR=1.2.3.4",
            "postgres://u:p@h/app?unix_socket=/tmp/s",
            "postgres://u:p@h:0/app",
            "not a url",
            "postgres:///app",
            "postgres://%2Fvar%2Frun%2Fpg/app",
        ] {
            assert!(dsn_host(bad).is_err(), "{bad}");
        }
    }
}
