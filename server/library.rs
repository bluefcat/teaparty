use crate::imaging::{self, Fingerprint};
use anyhow::{Context, Result, bail, ensure};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

pub fn normalize(tag: &str) -> String {
    tag.replace('_', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}
pub fn absolute(path: &Path) -> Result<PathBuf> {
    let p = path.canonicalize()?;
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
            return Ok(PathBuf::from(format!(r"\\{unc}")));
        }
        if let Some(drive) = s.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(drive));
        }
    }
    Ok(p)
}
pub fn atomic(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut temp =
        tempfile::NamedTempFile::new_in(path.parent().context("저장 폴더가 없습니다.")?)?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}
pub fn read_json(path: &Path) -> Result<Value> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(serde_json::from_str(s.trim_start_matches('\u{feff}'))
            .with_context(|| path.display().to_string())?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e.into()),
    }
}
#[derive(Serialize)]
pub struct Row {
    pub id: i64,
    pub name: String,
    pub path: String,
    pub mtime: i64,
    pub size: i64,
    pub hash: Option<String>,
    pub width: i64,
    pub height: i64,
    pub colors: Value,
    pub status: String,
    pub error: String,
    pub tags: Vec<String>,
    pub duplicate: bool,
    #[serde(skip)]
    pub pdq: Option<Fingerprint>,
}
pub struct Snapshot {
    pub rows: Vec<Row>,
    pub counts: Vec<(String, usize)>,
    weights: HashMap<String, f64>,
}
impl Snapshot {
    pub fn detail(&self, id: i64) -> Result<Value> {
        let target = self
            .rows
            .iter()
            .find(|r| r.id == id)
            .context("이미지가 라이브러리에 없습니다.")?;
        let sum = |row: &Row| {
            row.tags
                .iter()
                .filter_map(|t| self.weights.get(t))
                .sum::<f64>()
        };
        let tags: HashSet<_> = target
            .tags
            .iter()
            .filter(|s| s.as_str() != "중복")
            .collect();
        let target_sum = sum(target);
        let mut found = Vec::new();
        for row in self
            .rows
            .iter()
            .filter(|r| r.id != id && r.status == "ready")
        {
            let mut common = 0;
            let mut weight = 0.;
            for tag in &row.tags {
                if tags.contains(tag) {
                    common += 1;
                    weight += self.weights[tag];
                }
            }
            if common > 0 {
                found.push((weight / (target_sum + sum(row) - weight), common, row));
            }
        }
        found.sort_unstable_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then(b.1.cmp(&a.1))
                .then(b.2.id.cmp(&a.2.id))
        });
        let similar: Vec<_> = found
            .into_iter()
            .take(24)
            .map(|(s, _, row)| {
                let mut v = json!(row);
                v["similarity"] = json!((s * 100.).round() as i32);
                v
            })
            .collect();
        Ok(json!({"image":target,"similar":similar}))
    }
}
pub struct Library {
    pub dir: PathBuf,
    pub managed: PathBuf,
    pub thumbs: PathBuf,
    metadata: Mutex<Option<(i64, Arc<Snapshot>)>>,
}
impl Library {
    pub fn new(path: &Path) -> Result<Self> {
        fs::create_dir_all(path)?;
        let dir = absolute(path)?;
        let lib = Self {
            managed: dir.join("managed_images"),
            thumbs: dir.join("thumbnails"),
            dir,
            metadata: Mutex::default(),
        };
        fs::create_dir_all(&lib.managed)?;
        fs::create_dir_all(&lib.thumbs)?;
        let mut db = lib.connect()?;
        db.execute_batch("PRAGMA journal_mode=WAL;")?;
        let tx = db.transaction()?;
        tx.execute_batch(include_str!("schema.sql"))?;
        if !tx.prepare("SELECT pdq_quality FROM images LIMIT 0").is_ok() {
            tx.execute_batch("ALTER TABLE images ADD COLUMN pdq_quality INTEGER;")?;
        }
        for table in ["images", "tags", "tag_overrides"] {
            for action in ["insert", "update", "delete"] {
                tx.execute_batch(&format!("CREATE TRIGGER IF NOT EXISTS revision_{table}_{action} AFTER {action} ON {table} BEGIN UPDATE library_revision SET value=value+1 WHERE id=1; END;"))?;
            }
        }
        tx.commit()?;
        Ok(lib)
    }
    pub fn connect(&self) -> Result<Connection> {
        let db = Connection::open(self.dir.join("library.sqlite3"))?;
        db.busy_timeout(Duration::from_secs(30))?;
        db.pragma_update(None, "foreign_keys", true)?;
        Ok(db)
    }
    pub fn snapshot(&self) -> Result<Arc<Snapshot>> {
        let mut cache = self.metadata.lock();
        let mut db = self.connect()?;
        let tx = db.transaction()?;
        let revision = tx.query_row("SELECT value FROM library_revision WHERE id=1", [], |r| {
            r.get(0)
        })?;
        if let Some((version, snapshot)) = cache.as_ref() {
            if *version == revision {
                return Ok(snapshot.clone());
            }
        }
        let mut tags: HashMap<i64, Vec<String>> = HashMap::new();
        let mut stmt=tx.prepare("SELECT image_id,tag FROM (SELECT image_id,tag FROM tags EXCEPT SELECT image_id,tag FROM tag_overrides WHERE action='remove') UNION SELECT image_id,tag FROM tag_overrides WHERE action='add' ORDER BY 1,2")?;
        for entry in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
            let (id, tag) = entry?;
            tags.entry(id).or_default().push(tag);
        }
        let mut stmt=tx.prepare("SELECT id,path,COALESCE(mtime,0),COALESCE(size,0),hash,COALESCE(width,0),COALESCE(height,0),colors,COALESCE(status,''),COALESCE(error,''),pdq_quality FROM images ORDER BY id DESC")?;
        let mut rows = Vec::new();
        let mut counts = HashMap::new();
        let mut repeated = HashMap::new();
        let mut cursor = stmt.query([])?;
        while let Some(r) = cursor.next()? {
            let id = r.get(0)?;
            let path: String = r.get(1)?;
            let raw: Option<String> = r.get(4)?;
            let quality: Option<i32> = r.get(10)?;
            let pdq = raw.as_deref().zip(quality).and_then(|(h, quality)| {
                let mut bytes = [0; 32];
                hex::decode_to_slice(h, &mut bytes).ok()?;
                Some(Fingerprint { bytes, quality })
            });
            let hash = pdq.filter(|p| p.quality >= 50).and(raw);
            if let Some(h) = &hash {
                *repeated.entry(h.clone()).or_insert(0) += 1;
            }
            let name = Path::new(&path)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let colors = r
                .get::<_, Option<String>>(7)?
                .and_then(|v| serde_json::from_str(&v).ok())
                .unwrap_or(json!([]));
            let tags = tags.remove(&id).unwrap_or_default();
            for tag in &tags {
                *counts.entry(tag.clone()).or_insert(0usize) += 1;
            }
            rows.push(Row {
                id,
                path,
                name,
                mtime: r.get(2)?,
                size: r.get(3)?,
                hash,
                pdq,
                width: r.get(5)?,
                height: r.get(6)?,
                colors,
                status: r.get(8)?,
                error: r.get(9)?,
                tags,
                duplicate: false,
            });
        }
        let weights = counts
            .iter()
            .filter(|(t, _)| t.as_str() != "중복")
            .map(|(t, n)| (t.clone(), (rows.len() as f64 / *n as f64).ln_1p()))
            .collect();
        for row in &mut rows {
            if row.hash.as_ref().is_some_and(|h| repeated[h] > 1) {
                row.duplicate = true;
                row.tags.push("중복".into());
                *counts.entry("중복".into()).or_default() += 1;
            }
        }
        let mut counts: Vec<_> = counts.into_iter().collect();
        counts.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let s = Arc::new(Snapshot {
            rows,
            counts,
            weights,
        });
        *cache = Some((revision, s.clone()));
        Ok(s)
    }
    pub fn edit(&self, id: i64, add: &[String], remove: &[String]) -> Result<Value> {
        ensure!(
            !add.is_empty() || !remove.is_empty(),
            "변경할 태그를 입력해 주세요."
        );
        let mut db = self.connect()?;
        let tx = db.transaction()?;
        ensure!(
            tx.prepare("SELECT 1 FROM images WHERE id=?")?
                .exists([id])?,
            "이미지가 라이브러리에 없습니다."
        );
        for (list, action) in [(add, "add"), (remove, "remove")] {
            for t in list {
                let tag = normalize(t);
                if tag.is_empty() {
                    continue;
                }
                ensure!(tag != "중복", "중복 태그는 자동으로 표시됩니다.");
                tx.execute(
                    "INSERT OR REPLACE INTO tag_overrides VALUES(?,?,?)",
                    params![id, tag, action],
                )?;
            }
        }
        tx.commit()?;
        self.snapshot()?.detail(id)
    }
    pub fn colors(
        &self,
        points: &[(usize, [f32; 3])],
        allowed: &HashSet<i64>,
        limit: f32,
    ) -> Result<HashMap<i64, f32>> {
        let db = self.connect()?;
        let mut scores = HashMap::new();
        let mut stmt=db.prepare("SELECT id,lab,CASE WHEN lab IS NULL THEN grid END FROM images LEFT JOIN color_index ON id=image_id")?;
        let mut cur = stmt.query([])?;
        while let Some(row) = cur.next()? {
            let id = row.get(0)?;
            if !allowed.contains(&id) {
                continue;
            }
            let dist = match row.get_ref(1)? {
                rusqlite::types::ValueRef::Blob(b) => imaging::distance(b, points),
                _ => {
                    let g: Option<String> = row.get(2)?;
                    let grid = serde_json::from_str(g.as_deref().unwrap_or("[]"))?;
                    imaging::distance(&imaging::pack_grid(&grid), points)
                }
            };
            if dist <= limit {
                scores.insert(id, dist);
            }
        }
        Ok(scores)
    }
    pub fn export(&self) -> Result<Value> {
        let snap = self.snapshot()?;
        let mut freq = HashMap::new();
        for row in &snap.rows {
            *freq.entry(&row.name).or_insert(0) += 1;
        }
        Ok(Value::Object(
            snap.rows
                .iter()
                .map(|r| {
                    (
                        if freq[&r.name] == 1 {
                            r.name.clone()
                        } else {
                            r.path.clone()
                        },
                        json!(r.tags.join(", ")),
                    )
                })
                .collect(),
        ))
    }
    pub fn path(&self, id: i64) -> Result<PathBuf> {
        self.connect()?
            .query_row("SELECT path FROM images WHERE id=?", [id], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .map(PathBuf::from)
            .context("이미지가 라이브러리에 없습니다.")
    }
    pub fn save(&self, rec: &Record, tags: &[String], error: &str, signature: &str) -> Result<i64> {
        ensure!(
            imaging::stamp(&rec.path)? == rec.stamp,
            "분석 중 파일이 변경되었습니다."
        );
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let path = rec.path.to_string_lossy();
        let id = match tx
            .query_row("SELECT id FROM images WHERE path=?", [path.as_ref()], |r| {
                r.get(0)
            })
            .optional()?
        {
            Some(id) => id,
            None => {
                tx.execute("INSERT INTO image_sequence DEFAULT VALUES", [])?;
                tx.last_insert_rowid()
            }
        };
        tx.execute("INSERT INTO images(id,path,mtime,size,hash,pdq_quality,width,height,colors,grid,status,error,signature) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(path) DO UPDATE SET mtime=excluded.mtime,size=excluded.size,hash=excluded.hash,pdq_quality=excluded.pdq_quality,width=excluded.width,height=excluded.height,colors=excluded.colors,grid=excluded.grid,status=excluded.status,error=excluded.error,signature=excluded.signature",
           params![id,path,rec.stamp.0,rec.stamp.1,rec.pdq.map(|p|hex::encode(p.bytes)),rec.pdq.map(|p|p.quality),rec.width,rec.height,rec.colors.to_string(),rec.grid.to_string(),if error.is_empty(){"ready"}else{"error"},error,signature])?;
        tx.execute("DELETE FROM tags WHERE image_id=?", [id])?;
        {
            let mut insert = tx.prepare("INSERT OR IGNORE INTO tags VALUES(?,?)")?;
            for tag in tags {
                let t = normalize(tag);
                if !t.is_empty() && t != "중복" {
                    insert.execute(params![id, t])?;
                }
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO color_index VALUES(?,?)",
            params![id, imaging::pack_grid(&rec.grid)],
        )?;
        if !rec.thumbnail.is_empty() {
            atomic(&self.thumbs.join(format!("{id}.jpg")), &rec.thumbnail)?;
        }
        tx.commit()?;
        Ok(id)
    }
    pub fn upgrade_colors(&self) -> Result<()> {
        let db = self.connect()?;
        let mut stmt=db.prepare("SELECT id,path,mtime,size FROM images WHERE substr(ltrim(grid),1,1)='[' AND grid<>'[]'")?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    PathBuf::from(r.get::<_, String>(1)?),
                    (r.get(2)?, r.get(3)?),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, path, expected) in rows {
            if imaging::stamp(&path).ok() != Some(expected) {
                continue;
            }
            let Ok(image) = imaging::read_rgb(&path) else {
                continue;
            };
            let (colors, grid) = imaging::colors(&image);
            if imaging::stamp(&path).ok() != Some(expected) {
                continue;
            }
            let mut conn = self.connect()?;
            let tx = conn.transaction()?;
            if tx.execute(
                "UPDATE images SET colors=?,grid=? WHERE id=? AND mtime=? AND size=?",
                params![
                    serde_json::to_string(&colors)?,
                    grid.to_string(),
                    id,
                    expected.0,
                    expected.1
                ],
            )? > 0
            {
                tx.execute(
                    "INSERT OR REPLACE INTO color_index VALUES(?,?)",
                    params![id, imaging::pack_grid(&grid)],
                )?;
            }
            tx.commit()?;
        }
        Ok(())
    }
}
pub struct Record {
    pub path: PathBuf,
    pub stamp: (i64, i64),
    pub pdq: Option<Fingerprint>,
    pub width: u32,
    pub height: u32,
    pub colors: Value,
    pub grid: Value,
    pub thumbnail: Vec<u8>,
}
impl Record {
    pub fn empty(path: PathBuf) -> Result<Self> {
        Ok(Self {
            stamp: imaging::stamp(&path)?,
            path,
            pdq: None,
            width: 0,
            height: 0,
            colors: json!([]),
            grid: json!([]),
            thumbnail: vec![],
        })
    }
}
pub fn tag_list(v: &Value) -> Result<Vec<String>> {
    if v.is_null() {
        return Ok(vec![]);
    }
    let Ok(tags) = serde_json::from_value::<Vec<String>>(v.clone()) else {
        bail!("태그 목록 형식이 올바르지 않습니다.")
    };
    Ok(tags)
}
