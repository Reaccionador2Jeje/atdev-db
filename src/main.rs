mod storage;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use tiny_http::{Response, Server, StatusCode};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Table {
    name: String,
    columns: Vec<String>,
    types: Vec<String>,
    #[serde(default)]
    primary: Option<usize>,
    rows: Vec<Vec<Value>>,
}

struct Database {
    pending: std::cell::RefCell<std::collections::BTreeMap<String,Table>>,
    directory: PathBuf,
}

impl Database {
    fn new() -> Result<Self> {
        let directory = env::var("ATDEV_DB_PATH").unwrap_or_else(|_| "./atdev-data".into());
        Self::at(PathBuf::from(directory))
    }

    fn at(directory: PathBuf) -> Result<Self> {
        fs::create_dir_all(&directory).context("could not create database directory")?;
        Ok(Self { directory, pending: Default::default() })
    }

    fn table_path(&self, name: &str) -> Result<PathBuf> {
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            bail!("invalid table name");
        }
        Ok(self.directory.join(format!("{name}.adb")))
    }

    fn statement(&self, sql: &str) -> Result<String> {
        let mut output = Vec::new();
        for statement in split_statements(sql) {
            let tokens = tokenize(statement)?;
            if tokens.is_empty() { continue; }
            let result = match tokens[0].to_ascii_uppercase().as_str() {
                "CREATE" => self.create_table(&tokens),
                "INSERT" => self.insert(&tokens),
                "SELECT" => self.select(&tokens),
                "UPDATE" => self.update(&tokens),
                "DELETE" => self.delete(&tokens),
                other => bail!("unsupported statement '{other}' (supported: CREATE, INSERT, SELECT, UPDATE, DELETE)"),
            }?;
            if !result.is_empty() { output.push(result); }
        }
        Ok(output.join("\n\n"))
    }

    fn create_table(&self, t: &[String]) -> Result<String> {
        if t.len() < 6 || !eq(&t[1], "TABLE") { bail!("syntax: CREATE TABLE name (column TYPE, ...)"); }
        let name = t[2].clone();
        let path = self.table_path(&name)?;
        if path.try_exists()? || path.with_extension("json").try_exists()? || self.pending.borrow().contains_key(&name) { bail!("table '{name}' already exists"); }
        if t[3] != "(" || *t.last().unwrap() != ")" { bail!("syntax: CREATE TABLE name (column TYPE, ...)"); }
        let mut columns = Vec::new();
        let mut types = Vec::new();
        let mut primary = None;
        let mut i = 4;
        while i < t.len() - 1 {
            let col = t[i].clone();
            let kind = t.get(i + 1).ok_or_else(|| anyhow!("missing type for column '{col}'"))?.to_ascii_uppercase();
            if !["TEXT", "INTEGER", "REAL", "BOOLEAN"].contains(&kind.as_str()) {
                bail!("unsupported type '{kind}' for column '{col}'");
            }
            if columns.iter().any(|c| c == &col) { bail!("duplicate column '{col}'"); }
            columns.push(col);
            types.push(kind);
            i += 2;
            if t.get(i).is_some_and(|v| eq(v,"PRIMARY")) {
                if primary.is_some() || !t.get(i+1).is_some_and(|v| eq(v,"KEY")) {
                    bail!("expected a single PRIMARY KEY");
                }
                if types.last().unwrap() == "REAL" { bail!("REAL primary keys unsupported"); }
                primary = Some(columns.len()-1);
                i += 2;
            }
            if i < t.len() - 1 {
                if t[i] != "," { bail!("expected ',' between columns"); }
                i += 1;
            }
        }
        if columns.is_empty() { bail!("a table must have at least one column"); }
        self.save(&Table { name, columns, types, primary, rows: Vec::new() })?;
        Ok("CREATE TABLE: table created".into())
    }

    fn insert(&self, t: &[String]) -> Result<String> {
        if t.len() < 7 || !eq(&t[1], "INTO") || !eq(&t[3], "VALUES") {
            bail!("syntax: INSERT INTO table VALUES (...), (...)");
        }
        let mut table = self.load(&t[2])?;
        let before = table.rows.len();
        let mut p = Cursor(&t[4..]);
        loop {
            p.require("(")?;
            let mut row = Vec::new();
            for (i, kind) in table.types.iter().enumerate() {
                if i > 0 { p.require(",")?; }
                let v = parse_value(p.next()?)?;
                validate_type(&v, kind).with_context(|| format!("invalid value for column '{}'", table.columns[i]))?;
                row.push(v);
            }
            p.require(")")?;
            table.rows.push(row);
            if !p.take(",") { break; }
        }
        p.finish()?;
        self.save(&table)?;
        let n = table.rows.len() - before;
        Ok(format!("INSERT: {n} {} added to '{}'", if n == 1 {"row"} else {"rows"}, table.name))
    }

    fn select(&self, t: &[String]) -> Result<String> {
        let mut p = Cursor(&t[1..]);
        let count = p.0.get(1).map(String::as_str) == Some("(") && p.take("COUNT");
        let mut names = Vec::new();
        if count {
            p.require("(")?;
            p.require("*")?;
            p.require(")")?;
        } else if !p.take("*") {
            loop {
                names.push(p.next()?);
                if !p.take(",") { break; }
            }
        }
        p.require("FROM")?;
        let mut table = self.load(p.next()?)?;
        let selected: Vec<usize> = if names.is_empty() {
            (0..table.columns.len()).collect()
        } else {
            names.into_iter().map(|name| column(&table, name)).collect::<Result<_>>()?
        };
        let filter = p.filter(&table)?;
        if let [group] = filter.0.as_slice() {
            if let [(i, "=", value)] = group.as_slice() {
                if table.primary == Some(*i) {
                    let index = storage::Index::build(&table,*i)?;
                    let hit = index.lookup(&table,*i,value);
                    table.rows = hit.into_iter().map(|id| table.rows[id].clone()).collect();
                }
            }
        }
        table.rows.retain(|row| filter.matches(row));
        if count {
            p.finish()?;
            return Ok(format!("COUNT(*)\n--------\n{}\n(1 rows)", table.rows.len()));
        }
        if p.take("ORDER") {
            p.require("BY")?;
            let mut keys = Vec::new();
            loop {
                let i = column(&table, p.next()?)?;
                let desc = p.take("DESC");
                if !desc { p.take("ASC"); }
                keys.push((i, desc));
                if !p.take(",") { break; }
            }
            table.rows.sort_by(|a,b| {
                for &(i, desc) in &keys {
                    let ord = ordering(&a[i], &b[i]);
                    if !ord.is_eq() { return if desc { ord.reverse() } else { ord }; }
                }
                std::cmp::Ordering::Equal
            });
        }
        let limit = p.size("LIMIT", usize::MAX)?;
        let offset = p.size("OFFSET", 0)?;
        p.finish()?;
        table.rows = table.rows.into_iter().skip(offset).take(limit).collect();
        let headers: Vec<String> = selected.iter().map(|i| table.columns[*i].clone()).collect();
        let mut output = vec![headers.join(" | "), "-".repeat(headers.join(" | ").len())];
        for row in &table.rows {
            output.push(selected.iter().map(|i| display(&row[*i])).collect::<Vec<_>>().join(" | "));
        }
        output.push(format!("({} rows)", table.rows.len()));
        Ok(output.join("\n"))
    }

    fn update(&self, t: &[String]) -> Result<String> {
        if t.len() < 6 || !eq(&t[2], "SET") { bail!("syntax: UPDATE table SET column = value [WHERE column = value]"); }
        let where_at = find_keyword(&t[3..], "WHERE").map(|i| i+3).unwrap_or(t.len());
        let assignments = parse_assignments(&t[3..where_at])?;
        let mut table = self.load(&t[1])?;
        let mut parsed = Vec::new();
        for (column, value) in assignments {
            let index = table.columns.iter().position(|c| c == &column).ok_or_else(|| anyhow!("unknown column '{column}'"))?;
            validate_type(&value, &table.types[index])?;
            parsed.push((index, value));
        }
        let mut p = Cursor(&t[where_at..]);
        let filter = p.filter(&table)?;
        p.finish()?;
        let mut changed = 0;
        for row in &mut table.rows {
            if filter.matches(row) {
                for (i, value) in &parsed { row[*i] = value.clone(); }
                changed += 1;
            }
        }
        self.save(&table)?;
        Ok(format!("UPDATE: {changed} row(s) changed"))
    }

    fn delete(&self, t: &[String]) -> Result<String> {
        if t.len() < 3 || !eq(&t[1], "FROM") { bail!("syntax: DELETE FROM table [WHERE column = value]"); }
        let mut table = self.load(&t[2])?;
        let before = table.rows.len();
        let mut p = Cursor(&t[3..]);
        let filter = p.filter(&table)?;
        p.finish()?;
        table.rows.retain(|row| !filter.matches(row));
        let removed = before - table.rows.len();
        self.save(&table)?;
        Ok(format!("DELETE: {removed} row(s) removed"))
    }
}


fn split_statements(sql: &str) -> Vec<&str> {
    let mut statements = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut chars = sql.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if ch == '\'' {
            if quoted && chars.peek().map(|(_, next)| *next) == Some('\'') {
                chars.next();
            } else {
                quoted = !quoted;
            }
        } else if ch == ';' && !quoted {
            let part = sql[start..index].trim();
            if !part.is_empty() { statements.push(part); }
            start = index + 1;
        }
    }
    let tail = sql[start..].trim();
    if !tail.is_empty() { statements.push(tail); }
    statements
}

fn eq(a: &str, b: &str) -> bool { a.eq_ignore_ascii_case(b) }

fn tokenize(sql: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = sql.chars().peekable();
    let mut quote = false;
    while let Some(ch) = chars.next() {
        if ch == '\'' {
            current.push(ch);
            if quote && chars.peek() == Some(&'\'') {
                current.push(chars.next().unwrap());
            } else {
                quote = !quote;
            }
        } else if !quote && (ch.is_whitespace() || ch == ',' || ch == '(' || ch == ')' || ch == ';' || ch == '=' || ch == '>' || ch == '<' || ch == '!') {
            if !current.is_empty() { out.push(std::mem::take(&mut current)); }
            if ch == '>' || ch == '<' || ch == '!' {
                let mut operator = ch.to_string();
                if chars.peek() == Some(&'=') || (ch == '<' && chars.peek() == Some(&'>')) { operator.push(chars.next().unwrap()); }
                out.push(operator);
            } else if ch == ',' || ch == '(' || ch == ')' || ch == '=' {
                out.push(ch.to_string());
            }
        } else {
            current.push(ch);
        }
    }
    if quote { bail!("unterminated string literal"); }
    if !current.is_empty() { out.push(current); }
    Ok(out)
}

fn parse_value(token: &str) -> Result<Value> {
    if token.starts_with('\'') && token.ends_with('\'') && token.len() >= 2 {
        return Ok(Value::String(token[1..token.len()-1].replace("''", "'")));
    }
    if token.eq_ignore_ascii_case("true") { return Ok(Value::Bool(true)); }
    if token.eq_ignore_ascii_case("false") { return Ok(Value::Bool(false)); }
    if let Ok(n) = token.parse::<i64>() { return Ok(Value::from(n)); }
    if let Ok(n) = token.parse::<f64>() { return serde_json::Number::from_f64(n).map(Value::Number).ok_or_else(|| anyhow!("invalid number")); }
    bail!("invalid SQL value '{token}'")
}

fn validate_type(value: &Value, kind: &str) -> Result<()> {
    let valid = match kind {
        "TEXT" => value.is_string(),
        "INTEGER" => value.as_i64().is_some(),
        "REAL" => value.is_number(),
        "BOOLEAN" => value.is_boolean(),
        _ => false,
    };
    if !valid { bail!("expected {kind}"); }
    Ok(())
}

fn find_keyword(tokens: &[String], keyword: &str) -> Option<usize> {
    tokens.iter().position(|t| eq(t, keyword))
}

fn column(table: &Table, name: &str) -> Result<usize> {
    table.columns.iter().position(|c| c == name).ok_or_else(|| anyhow!("unknown column '{name}'"))
}

fn ordering(a: &Value, b: &Value) -> std::cmp::Ordering {
    if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
        return x.cmp(&y);
    }
    if let (Some(x), Some(y)) = (a.as_f64(), b.as_f64()) {
        return x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal);
    }
    if let (Some(x), Some(y)) = (a.as_bool(), b.as_bool()) {
        return x.cmp(&y);
    }
    a.as_str().cmp(&b.as_str())
}

// Each inner group is a conjunction. OR separates groups.
struct Filter<'a>(Vec<Vec<(usize, &'a str, Value)>>);

impl Filter<'_> {
    fn matches(&self, row: &[Value]) -> bool {
        self.0.is_empty() || self.0.iter().any(|group| group.iter().all(|(i, op, value)| {
            let ord = ordering(&row[*i], value);
            match *op {
                "=" => ord.is_eq(),
                "!=" | "<>" => !ord.is_eq(),
                ">" => ord.is_gt(),
                "<" => ord.is_lt(),
                ">=" => !ord.is_lt(),
                "<=" => !ord.is_gt(),
                _ => false,
            }
        }))
    }
}

struct Cursor<'a>(&'a [String]);

impl<'a> Cursor<'a> {
    fn next(&mut self) -> Result<&'a str> {
        let (first, rest) = self.0.split_first().context("unexpected end of statement")?;
        self.0 = rest;
        Ok(first)
    }

    fn take(&mut self, word: &str) -> bool {
        if self.0.first().is_some_and(|s| eq(s, word)) {
            self.0 = &self.0[1..];
            true
        } else { false }
    }

    fn require(&mut self, word: &str) -> Result<()> {
        if !self.take(word) { bail!("expected {word}"); }
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        if let Some(word) = self.0.first() { bail!("unexpected token '{word}'"); }
        Ok(())
    }

    fn size(&mut self, word: &str, default: usize) -> Result<usize> {
        if !self.take(word) { return Ok(default); }
        self.next()?.parse().with_context(|| format!("expected nonnegative integer after {word}"))
    }

    fn filter(&mut self, table: &Table) -> Result<Filter<'a>> {
        let mut groups = Vec::new();
        if self.take("WHERE") {
            loop {
                let mut group = Vec::new();
                loop {
                    let i = column(table, self.next()?)?;
                    let op = self.next()?;
                    if !matches!(op, "=" | "!=" | "<>" | "<" | ">" | "<=" | ">=") {
                        bail!("invalid comparison '{op}'");
                    }
                    let value = parse_value(self.next()?)?;
                    validate_type(&value, &table.types[i])?;
                    group.push((i, op, value));
                    if !self.take("AND") { break; }
                }
                groups.push(group);
                if !self.take("OR") { break; }
            }
        }
        Ok(Filter(groups))
    }
}

fn parse_assignments(tokens: &[String]) -> Result<Vec<(String, Value)>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if i + 2 >= tokens.len() || tokens[i + 1] != "=" { bail!("SET expects column = value"); }
        out.push((tokens[i].clone(), parse_value(&tokens[i + 2])?));
        i += 3;
        if i < tokens.len() {
            if tokens[i] != "," { bail!("expected comma between assignments"); }
            i += 1;
        }
    }
    if tokens.last().is_some_and(|s| s == ",") { bail!("trailing comma in SET"); }
    if out.is_empty() { bail!("at least one assignment is required"); }
    Ok(out)
}

fn display(value: &Value) -> String {
    match value { Value::String(s) => s.clone(), _ => value.to_string() }
}

#[derive(Deserialize)]
struct QueryRequest {
    database: String,
    sql: String,
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() { return false; }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right.iter()) { difference |= a ^ b; }
    difference == 0
}

fn run_server() -> Result<()> {
    let address = env::var("ATDEV_DB_BIND").unwrap_or_else(|_| "127.0.0.1:8788".into());
    let root = PathBuf::from(env::var("ATDEV_DB_PATH").unwrap_or_else(|_| "./atdev-data".into()));
    fs::create_dir_all(&root)?;
    let token = env::var("ATDEV_DB_TOKEN").ok().filter(|value| !value.trim().is_empty());
    if token.as_ref().is_some_and(|value| value.len() < 32) {
        bail!("ATDEV_DB_TOKEN must contain at least 32 characters");
    }
    let loopback = address.starts_with("127.0.0.1:")
        || address.starts_with("localhost:")
        || address.starts_with("[::1]:")
        || address.starts_with("::1:");
    if !loopback && token.is_none() {
        bail!("ATDEV_DB_TOKEN is required when binding outside loopback interfaces");
    }
    let server = Server::http(&address).map_err(|e| anyhow!("could not bind AtDev DB server: {e}"))?;
    println!("AtDev DB API listening on http://{address}");
    for mut request in server.incoming_requests() {
        let url = request.url().to_string();
        if request.method().as_str() == "GET" && url == "/health" {
            let response = Response::from_string(r#"{"status":"ok","service":"atdev-db"}"#)
                .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").map_err(|_| anyhow!("invalid response header"))?);
            let _ = request.respond(response);
            continue;
        }
        if request.method().as_str() != "POST" || url != "/v1/query" {
            let response = Response::from_string(r#"{"error":"not found"}"#)
                .with_status_code(StatusCode(404))
                .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").map_err(|_| anyhow!("invalid response header"))?);
            let _ = request.respond(response);
            continue;
        }
        if let Some(expected_token) = token.as_deref() {
            let expected = format!("Bearer {expected_token}");
            let supplied = request.headers().iter()
                .find(|header| header.field.equiv("Authorization"))
                .map(|header| header.value.as_str())
                .unwrap_or("");
            if !constant_time_equal(supplied.as_bytes(), expected.as_bytes()) {
                let response = Response::from_string(r#"{"ok":false,"error":"unauthorized"}"#)
                    .with_status_code(StatusCode(401))
                    .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").map_err(|_| anyhow!("invalid response header"))?);
                let _ = request.respond(response);
                continue;
            }
        }
        let mut body = String::new();
        let result = request.as_reader().take(1_048_577).read_to_string(&mut body)
            .and_then(|_| if body.len() > 1_048_576 { Err(io::Error::new(io::ErrorKind::InvalidData, "request body exceeds 1 MiB")) } else { Ok(body.len()) })
            .context("could not read request body")
            .and_then(|_| serde_json::from_str::<QueryRequest>(&body).context("invalid JSON request"));
        let response_body = match result {
            Ok(input) if !input.sql.trim().is_empty() && input.sql.len() <= 10_000
                && !input.database.is_empty() && input.database.len() <= 80
                && input.database.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') =>
            {
                match Database::at(root.join(&input.database)).and_then(|db| db.execute(&input.sql)) {
                    Ok(output) => serde_json::json!({"ok": true, "result": output}).to_string(),
                    Err(error) => serde_json::json!({"ok": false, "error": format!("{error:#}")}).to_string(),
                }
            }
            Ok(_) => serde_json::json!({"ok": false, "error": "invalid query or database name"}).to_string(),
            Err(error) => serde_json::json!({"ok": false, "error": format!("{error:#}")}).to_string(),
        };
        let response = Response::from_string(response_body)
            .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").map_err(|_| anyhow!("invalid response header"))?);
        let _ = request.respond(response);
    }
    Ok(())
}

fn main() -> Result<()> {
    if env::args().any(|arg| arg == "--server") { return run_server(); }
    let db = Database::new()?;
    println!("AtDev DB 0.1.0-alpha — experimental SQL database");
    println!("Data directory: {} | type .exit to quit", db.directory.display());
    let stdin = io::stdin();
    loop {
        print!("atdev-db> ");
        io::stdout().flush()?;
        let mut line = String::new();
        if stdin.read_line(&mut line)? == 0 { break; }
        let sql = line.trim();
        if sql.is_empty() { continue; }
        if sql.eq_ignore_ascii_case(".exit") || sql.eq_ignore_ascii_case(".quit") { break; }
        match db.execute(sql) {
            Ok(output) if !output.is_empty() => println!("{output}"),
            Ok(_) => {},
            Err(error) => eprintln!("ERROR: {error:#}"),
        }
    }
    println!("Goodbye.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Result<Database> {
        let db = Database::at(env::temp_dir().join(format!("atdev-{}-{name}", std::process::id())))?;
        db.execute("CREATE TABLE t (id INTEGER, label TEXT, ok BOOLEAN);
                    INSERT INTO t VALUES (1,'b',true),(2,'a',false),(3,'a',true)")?;
        Ok(db)
    }

    #[test]
    fn query() -> Result<()> {
        let db = fixture("query")?;
        assert_eq!(db.execute("SELECT id FROM t ORDER BY label, id DESC LIMIT 1 OFFSET 1")?, "id\n--\n2\n(1 rows)");
        assert_eq!(db.execute("SELECT COUNT(*) FROM t WHERE id=1 OR id<>1 AND ok=true")?, "COUNT(*)\n--------\n2\n(1 rows)");
        assert!(db.execute("SELECT * FROM t LIMIT -1").is_err());
        fs::remove_dir_all(db.directory)?;
        Ok(())
    }

    #[test]
    fn rejected_writes() -> Result<()> {
        let db = fixture("reject")?;
        let before = fs::read(db.table_path("t")?)?;
        for sql in ["DELETE FROM t WHRE id=2", "DELETE FROM t WHERE id>0 AND",
                    "UPDATE t SET ok=false WHERE id=1 garbage", "UPDATE WHERE SET ok=true",
                    "INSERT INTO t VALUES (4,'x',true),(5,'y',42)"] {
            assert!(db.execute(sql).is_err(), "{sql}");
            assert_eq!(fs::read(db.table_path("t")?)?, before);
        }
        fs::remove_dir_all(db.directory)?;
        Ok(())
    }

    #[test]
    fn mutations() -> Result<()> {
        let db = fixture("mutate")?;
        db.execute("UPDATE t SET label='x' WHERE id!=1 AND ok=true;
                    DELETE FROM t WHERE id=1 OR ok=false")?;
        assert_eq!(db.execute("SELECT label FROM t")?, "label\n-----\nx\n(1 rows)");
        fs::remove_dir_all(db.directory)?;
        Ok(())
    }
}

#[cfg(test)]
mod durability {
    use super::*;
    #[test]
    fn transactions() -> Result<()> {
        let db = Database::at(env::temp_dir().join(format!("txn-{}",std::process::id())))?;
        db.execute("CREATE TABLE a (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO a VALUES (1,'ñ'),(2,'z')")?;
        assert!(db.execute("BEGIN; DELETE FROM a WHERE id=1; INSERT INTO a VALUES (2,'bad'); COMMIT").is_err());
        assert!(db.execute("UPDATE a SET id=1").is_err());
        db.execute("BEGIN; DELETE FROM a; ROLLBACK")?;
        assert!(db.execute("SELECT v FROM a WHERE id=1")?.contains("ñ"));
        assert_eq!(db.load("a")?.rows.len(),2);
        let ids = (0..1100).rev().map(|i|format!("({i})")).collect::<Vec<_>>().join(",");
        db.execute(&format!("BEGIN; CREATE TABLE b (id INTEGER PRIMARY KEY); INSERT INTO b VALUES {ids}; COMMIT"))?;
        assert_eq!(db.execute("SELECT id FROM b WHERE id=1024")?,"id\n--\n1024\n(1 rows)");
        fs::remove_dir_all(db.directory)?;
        Ok(())
    }
}
