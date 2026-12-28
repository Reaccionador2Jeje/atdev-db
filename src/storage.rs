use super::*;
use std::fs::File;

fn put(out: &mut Vec<u8>, data: &[u8]) {
    out.extend((data.len() as u64).to_le_bytes());
    out.extend(data);
}

fn read<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    let (head, tail) = input.split_at_checked(len).context("truncated binary record")?;
    *input = tail;
    Ok(head)
}

fn number(input: &mut &[u8]) -> Result<u64> {
    Ok(u64::from_le_bytes(read(input, 8)?.try_into()?))
}

fn field<'a>(input: &mut &'a [u8]) -> Result<&'a [u8]> {
    let len = usize::try_from(number(input)?)?;
    read(input, len)
}

fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(14695981039346656037, |h,b| (h ^ u64::from(*b)).wrapping_mul(1099511628211))
}

fn seal(mut bytes: Vec<u8>) -> Vec<u8> {
    let sum = checksum(&bytes);
    bytes.extend(sum.to_le_bytes());
    bytes
}

fn open<'a>(bytes: &'a [u8], magic: &[u8]) -> Result<&'a [u8]> {
    let (body, sum) = bytes.split_at(bytes.len().saturating_sub(8));
    if sum != checksum(body).to_le_bytes() { bail!("checksum mismatch"); }
    body.strip_prefix(magic).context("unsupported format")
}

fn encode(t: &Table) -> Result<Vec<u8>> {
    let mut out = b"ADB1".to_vec();
    put(&mut out, &serde_json::to_vec(&(&t.name,&t.columns,&t.types,t.primary))?);
    for row in &t.rows {
        for v in row {
            if let Some(i) = v.as_i64() {
                out.push(0);
                out.extend(i.to_le_bytes());
            } else if let Some(f) = v.as_f64() {
                out.push(1);
                out.extend(f.to_le_bytes());
            } else if let Some(s) = v.as_str() {
                out.push(2);
                put(&mut out, s.as_bytes());
            } else {
                out.push(if v.as_bool().context("bad value")? { 3 } else { 4 });
            }
        }
    }
    Ok(seal(out))
}

fn decode(bytes: &[u8]) -> Result<Table> {
    let mut input = open(bytes,b"ADB1")?;
    let (name,columns,types,primary): (String,Vec<String>,Vec<String>,Option<usize>) =
        serde_json::from_slice(field(&mut input)?)?;
    if columns.is_empty() { bail!("empty schema"); }
    let mut rows = Vec::new();
    while !input.is_empty() {
        let mut row = Vec::new();
        for _ in &columns {
            row.push(match read(&mut input,1)?[0] {
                0 => Value::from(number(&mut input)? as i64),
                1 => Value::from(f64::from_bits(number(&mut input)?)),
                2 => Value::from(std::str::from_utf8(field(&mut input)?)?),
                3 => Value::Bool(true),
                4 => Value::Bool(false),
                _ => bail!("unknown cell tag"),
            });
        }
        rows.push(row);
    }
    let t = Table { name,columns,types,primary,rows };
    validate(&t)?;
    Ok(t)
}

fn validate(t: &Table) -> Result<()> {
    if t.columns.is_empty() || t.columns.len()!=t.types.len() ||
       t.primary.is_some_and(|i| i>=t.columns.len()) { bail!("invalid schema"); }
    for row in &t.rows {
        if row.len()!=t.columns.len() { bail!("invalid row width"); }
        for (v,k) in row.iter().zip(&t.types) { validate_type(v,k)?; }
    }
    if let Some(i) = t.primary { Index::build(t,i)?; }
    Ok(())
}

// Bulk-loaded B+ tree. Leaves are consecutive in the arena, with
// internal separators holding the smallest key of each right child.
enum Node {
    Leaf(Vec<usize>),
    Branch(Vec<usize>,Vec<usize>),
}
pub(super) struct Index(Vec<Node>);

impl Index {
    pub(super) fn build(t: &Table, col: usize) -> Result<Self> {
        let key = |i: usize| &t.rows[i][col];
        let mut ids: Vec<_> = (0..t.rows.len()).collect();
        ids.sort_by(|a,b| ordering(key(*a),key(*b)));
        if ids.windows(2).any(|w| ordering(key(w[0]),key(w[1])).is_eq()) {
            bail!("duplicate primary key");
        }
        let mut nodes = Vec::new();
        let mut level = Vec::new();
        for chunk in ids.chunks(32) {
            level.push((chunk[0],nodes.len()));
            nodes.push(Node::Leaf(chunk.to_vec()));
        }
        while level.len()>1 {
            let mut next = Vec::new();
            for chunk in level.chunks(32) {
                next.push((chunk[0].0,nodes.len()));
                nodes.push(Node::Branch(chunk.iter().skip(1).map(|x| x.0).collect(),
                                        chunk.iter().map(|x| x.1).collect()));
            }
            level = next;
        }
        Ok(Self(nodes))
    }

    pub(super) fn lookup(&self,t:&Table,col:usize,v:&Value) -> Option<usize> {
        let cmp = |id:&usize| ordering(&t.rows[*id][col],v);
        let mut node = self.0.last()?;
        loop {
            match node {
                Node::Leaf(ids) => return ids.binary_search_by(cmp).ok().map(|i| ids[i]),
                Node::Branch(keys,children) => {
                    node = &self.0[children[keys.partition_point(|k| !cmp(k).is_gt())]];
                }
            }
        }
    }
}

impl Database {
    pub(super) fn load(&self,name:&str) -> Result<Table> {
        let path = self.table_path(name)?;
        if let Some(t) = self.pending.borrow().get(name) { return Ok(t.clone()); }
        let t = if path.try_exists()? {
            decode(&fs::read(path)?)?
        } else {
            let t: Table = serde_json::from_slice(&fs::read(path.with_extension("json"))?)?;
            validate(&t)?;
            t
        };
        if t.name != name { bail!("table name mismatch"); }
        Ok(t)
    }

    pub(super) fn save(&self,t:&Table) -> Result<()> {
        validate(t)?;
        self.pending.borrow_mut().insert(t.name.clone(),t.clone());
        Ok(())
    }

    fn sync_dir(&self) -> Result<()> {
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    fn install(&self,path:PathBuf,data:&[u8]) -> Result<()> {
        let tmp = path.with_extension("tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        fs::rename(tmp,path)?;
        self.sync_dir()
    }

    fn journal(&self) -> Result<Vec<u8>> {
        let mut wal = b"AWL1".to_vec();
        for t in self.pending.borrow().values() { put(&mut wal,&encode(t)?); }
        Ok(seal(wal))
    }

    pub(super) fn recover(&self) -> Result<()> {
        let path = self.directory.join(".commit.wal");
        if !path.try_exists()? { return Ok(()); }
        let bytes = fs::read(&path)?;
        let mut input = open(&bytes,b"AWL1")?;
        while !input.is_empty() {
            let image = field(&mut input)?;
            let table = decode(image)?;
            self.install(self.table_path(&table.name)?,image)?;
        }
        fs::remove_file(path)?;
        self.sync_dir()
    }

    pub(super) fn execute(&self,sql:&str) -> Result<String> {
        let lock = File::options().create(true).truncate(false).read(true).write(true)
            .open(self.directory.join(".db.lock"))?;
        lock.lock()?;
        self.pending.borrow_mut().clear();
        self.recover()?;
        let result = self.run_batch(sql);
        self.pending.borrow_mut().clear();
        result
    }

    fn run_batch(&self,sql:&str) -> Result<String> {
        let mut parts = split_statements(sql);
        let explicit = parts.first().is_some_and(|s| eq(s,"BEGIN"));
        let mut rollback = false;
        if explicit {
            parts.remove(0);
            let end = parts.pop().context("expected COMMIT or ROLLBACK in same request")?;
            rollback = eq(end,"ROLLBACK");
            if !rollback && !eq(end,"COMMIT") { bail!("expected COMMIT or ROLLBACK"); }
        }
        let mut output = Vec::new();
        for stmt in parts {
            output.push(self.statement(stmt)?);
        }
        if rollback { return Ok("ROLLBACK".into()); }
        if !self.pending.borrow().is_empty() {
            self.install(self.directory.join(".commit.wal"),&self.journal()?)
                .context("WAL write failed; check commit status before retry")?;
            self.recover().context("committed; recovery required before retrying reads")?;
        }
        if explicit { output.push("COMMIT".into()); }
        Ok(output.join("\n\n"))
    }
}

#[test]
fn interrupted_checkpoint() -> Result<()> {
    let db = Database::at(env::temp_dir().join(format!("redo-{}",std::process::id())))?;
    fs::write(db.directory.join("a.json"), r#"{"name":"a","columns":["id"],"types":["INTEGER"],"rows":[[1]]}"#)?;
    db.statement("INSERT INTO a VALUES (2)")?;
    db.statement("CREATE TABLE b (v BOOLEAN)")?;
    let wal = db.journal()?;
    db.install(db.directory.join(".commit.wal"),&wal)?;
    db.install(db.table_path("a")?,&encode(&db.load("a")?)?)?;
    let reopened = Database::at(db.directory.clone())?;
    reopened.execute("SELECT * FROM b")?;
    assert_eq!(reopened.load("a")?.rows.len(),2);
    assert!(!db.directory.join(".commit.wal").exists());
    fs::write(db.directory.join(".commit.wal"),&wal[..wal.len()-1])?;
    assert!(reopened.execute("SELECT * FROM a").is_err());
    fs::remove_dir_all(db.directory)?;
    Ok(())
}
