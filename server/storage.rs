use crate::{
    imaging,
    library::{Library, absolute, atomic, read_json},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::{Component, Path, PathBuf},
};
use tempfile::NamedTempFile;
use uuid::Uuid;
use walkdir::WalkDir;

pub const MAX_UPLOAD: usize = 40 * 1024 * 1024;
fn filename(input: &str) -> Result<String> {
    let base = input.rsplit(['/', '\\']).next().unwrap_or("");
    let p = Path::new(base);
    ensure!(
        imaging::supported(p),
        "지원하지 않는 이미지 파일 형식입니다."
    );
    let mut stem: String = p
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or("")
        .chars()
        .map(|c| {
            if c.is_control() || r#"\/:*?"<>|"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect::<String>()
        .trim_matches([' ', '.'])
        .chars()
        .take(110)
        .collect();
    if stem.is_empty() {
        stem = "image".into();
    }
    let base = stem.split('.').next().unwrap_or("").to_ascii_uppercase();
    if matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (["COM", "LPT"].iter().any(|s| {
            base.strip_prefix(s)
                .is_some_and(|x| x.len() == 1 && x.as_bytes()[0].is_ascii_digit())
        }))
    {
        stem.insert(0, '_');
    }
    Ok(format!(
        "{stem}.{}",
        p.extension().unwrap().to_string_lossy().to_lowercase()
    ))
}
fn unique(folder: &Path, name: &str) -> PathBuf {
    let p = Path::new(name);
    let mut candidate = folder.join(p);
    let mut i = 0;
    while candidate.exists() {
        i += 1;
        candidate = folder.join(format!(
            "{} ({i}).{}",
            p.file_stem().unwrap().to_string_lossy(),
            p.extension().unwrap().to_string_lossy()
        ));
    }
    candidate
}
fn object(path: &Path) -> Result<Map<String, Value>> {
    read_json(path)?
        .as_object()
        .cloned()
        .context("JSON 객체가 필요합니다.")
}
fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}
fn indices(root: &Path) -> Result<(Map<String, Value>, Map<String, Value>)> {
    let mut imports = object(&root.join("imports.json"))?;
    let mut captions = object(&root.join("image_captions.json"))?;
    let journal = root.join("imports.journal");
    if journal.is_file() {
        for line in BufReader::new(File::open(journal)?).lines() {
            let Ok(item) = serde_json::from_str::<Value>(&line?) else {
                continue;
            };
            if let Some(name) = item["filename"].as_str() {
                if let Some(source) = item["source"].as_str() {
                    imports.insert(source.into(), json!(name));
                }
                if item["caption"].is_string() {
                    captions.insert(name.into(), item["caption"].clone());
                }
            }
        }
    }
    Ok((imports, captions))
}
fn commit(root: &Path, imports: &Map<String, Value>, captions: &Map<String, Value>) -> Result<()> {
    atomic(
        &root.join("imports.json"),
        &serde_json::to_vec_pretty(imports)?,
    )?;
    let path = root.join("image_captions.json");
    if path.exists() || !captions.is_empty() {
        atomic(&path, &serde_json::to_vec_pretty(captions)?)?;
    }
    remove(&root.join("imports.journal"))
}
pub fn compact(root: &Path) -> Result<()> {
    if root.join("imports.journal").is_file() {
        let (i, c) = indices(root)?;
        commit(root, &i, &c)?;
    }
    Ok(())
}
fn journal(root: &Path, source: Option<&Path>, name: &str, caption: Option<&str>) -> Result<()> {
    let mut stream = OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("imports.journal"))?;
    let mut line = serde_json::to_vec(&json!({"source":source,"filename":name,"caption":caption}))?;
    line.push(b'\n');
    stream.write_all(&line)?;
    stream.sync_data()?;
    Ok(())
}
pub fn folder(lib: &Library, path: &Path) -> Result<PathBuf> {
    let source = absolute(path)?;
    ensure!(source.is_dir(), "존재하는 폴더를 선택해 주세요.");
    ensure!(
        !source.starts_with(&lib.dir) && !lib.managed.starts_with(&source),
        "프로그램 데이터 폴더는 이미지 원본 폴더로 추가할 수 없습니다."
    );
    Ok(source)
}
pub fn files(source: &Path, cancel: impl Fn() -> bool) -> Result<(Vec<PathBuf>, Vec<String>)> {
    let mut paths = Vec::new();
    let mut errors = Vec::new();
    for entry in WalkDir::new(source)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            !e.file_type().is_symlink()
                && !(e.file_type().is_dir()
                    && [".git", ".venv", ".venv-gpu"]
                        .contains(&e.file_name().to_string_lossy().as_ref()))
        })
    {
        if cancel() {
            break;
        }
        match entry {
            Ok(e) if e.file_type().is_file() && imaging::supported(e.path()) => {
                paths.push(e.into_path())
            }
            Err(e) => errors.push(e.to_string()),
            _ => {}
        }
    }
    paths.sort();
    Ok((paths, errors))
}
pub fn pending(lib: &Library) -> PathBuf {
    lib.dir.join("pending_uploads")
}
pub fn staged(lib: &Library) -> Result<Vec<PathBuf>> {
    let dir = pending(lib);
    fs::create_dir_all(&dir)?;
    let mut paths = Vec::new();
    for item in fs::read_dir(dir)? {
        let item = item?;
        let path = item.path();
        if item.file_type()?.is_file() && imaging::supported(&path) && ticket_parts(&path).is_some()
        {
            paths.push((item.metadata()?.modified()?, path));
        }
    }
    paths.sort();
    Ok(paths.into_iter().map(|(_, p)| p).collect())
}
fn ticket_parts(path: &Path) -> Option<(&str, &str)> {
    let (ticket, name) = path.file_name()?.to_str()?.split_once('-')?;
    ((ticket.len() == 32 || ticket.len() == 64) && ticket.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some((ticket, name))
}
pub fn stage(lib: &Library, name: &str, content: &[u8]) -> Result<PathBuf> {
    ensure!(
        !content.is_empty() && content.len() <= MAX_UPLOAD,
        "이미지 파일 크기는 40MB 이하여야 합니다."
    );
    let name = filename(name)?;
    imaging::validate_bytes(content).context("유효하지 않은 이미지 파일입니다.")?;
    let path = pending(lib).join(format!("{}-{name}", Uuid::new_v4().simple()));
    atomic(&path, content)?;
    Ok(path)
}
pub fn finish_ticket(path: &Path) -> Result<()> {
    remove(path)?;
    remove(&path.with_extension("destination"))?;
    remove(&path.with_extension("import"))
}
pub fn staged_caption(path: &Path) -> Result<Option<String>> {
    Ok(read_json(&path.with_extension("import"))?["caption"]
        .as_str()
        .map(str::to_owned))
}
pub fn ticket_target(lib: &Library, stage: &Path) -> Result<PathBuf> {
    let (_, name) = ticket_parts(stage).context("잘못된 업로드 파일 이름")?;
    let marker = stage.with_extension("destination");
    let dest = if marker.exists() {
        let name = fs::read_to_string(&marker)?;
        ensure!(
            matches!(
                Path::new(&name).components().collect::<Vec<_>>().as_slice(),
                [Component::Normal(_)]
            ) && imaging::supported(Path::new(&name)),
            "잘못된 업로드 대상"
        );
        lib.managed.join(name)
    } else {
        let dest = unique(&lib.managed, &filename(name)?);
        atomic(
            &marker,
            dest.file_name().unwrap().to_string_lossy().as_bytes(),
        )?;
        dest
    };
    if !dest.exists() && fs::hard_link(stage, &dest).is_err() {
        publish(stage, &dest)?;
    }
    let info = read_json(&stage.with_extension("import"))?;
    if let Some(source) = info["source"].as_str() {
        journal(
            &lib.managed,
            Some(Path::new(source)),
            dest.file_name()
                .unwrap()
                .to_str()
                .context("파일 이름 오류")?,
            info["caption"].as_str(),
        )?;
    }
    Ok(dest)
}
fn publish(source: &Path, dest: &Path) -> Result<()> {
    let before = imaging::stamp(source)?;
    let mut src = File::open(source)?;
    let mut tmp = NamedTempFile::new_in(dest.parent().unwrap())?;
    std::io::copy(&mut src, &mut tmp)?;
    ensure!(
        imaging::stamp(source)? == before,
        "복사 중 원본 이미지가 변경되었습니다."
    );
    tmp.as_file().set_modified(src.metadata()?.modified()?)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(dest)?;
    Ok(())
}
pub fn stage_import(lib: &Library, source: &Path, caption: Option<&str>) -> Result<PathBuf> {
    let name = filename(&source.file_name().unwrap_or_default().to_string_lossy())?;
    let stage = pending(lib).join(format!("{}-{name}", Uuid::new_v4().simple()));
    let info = stage.with_extension("import");
    atomic(
        &info,
        &serde_json::to_vec(&json!({"source":source,"caption":caption}))?,
    )?;
    if let Err(e) = publish(source, &stage) {
        remove(&info)?;
        return Err(e);
    }
    Ok(stage)
}
pub fn migrate_layout(lib: &Library) -> Result<()> {
    let dirs: Vec<_> = fs::read_dir(&lib.managed)?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    if dirs.is_empty() {
        return compact(&lib.managed);
    }
    let sources = object(&lib.managed.join("sources.json"))?;
    let mut roots: Vec<_> = sources
        .iter()
        .filter_map(|(p, s)| Some((Path::new(p), Path::new(s.as_str()?))))
        .collect();
    roots.sort_by_key(|(p, _)| std::cmp::Reverse(p.components().count()));
    for dir in dirs {
        let (paths, _) = files(&dir, || false)?;
        for p in paths {
            let caption = read_json(&p.parent().unwrap().join("image_captions.json"))?;
            let name = p.file_name().unwrap().to_string_lossy();
            let dest = unique(&lib.managed, &filename(&name)?);
            let original = roots
                .iter()
                .find_map(|(old, new)| p.strip_prefix(old).ok().map(|r| new.join(r)));
            publish(&p, &dest)?;
            let mut db = lib.connect()?;
            let tx = db.transaction()?;
            let update = (|| -> Result<()> {
                tx.execute(
                    "UPDATE images SET path=? WHERE path=?",
                    rusqlite::params![dest.to_string_lossy(), p.to_string_lossy()],
                )?;
                journal(
                    &lib.managed,
                    original.as_deref(),
                    dest.file_name().unwrap().to_str().unwrap(),
                    caption[&*name].as_str(),
                )?;
                tx.commit()?;
                Ok(())
            })();
            if let Err(e) = update {
                remove(&dest)?;
                return Err(e);
            }
            remove(&p)?;
        }
    }
    compact(&lib.managed)
}
pub fn delete(lib: &Library, id: i64) -> Result<Value> {
    delete_with(lib, id, |p| Ok(trash::delete(p)?))
}
fn delete_with(lib: &Library, id: i64, trash: impl FnOnce(&Path) -> Result<()>) -> Result<Value> {
    let mut db = lib.connect()?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let path: PathBuf = tx
        .query_row("SELECT path FROM images WHERE id=?", [id], |r| {
            r.get::<_, String>(0)
        })?
        .into();
    ensure!(
        path.parent() == Some(lib.managed.as_path())
            && path.is_file()
            && !path.symlink_metadata()?.is_symlink()
            && absolute(&path)?.parent() == Some(&lib.managed),
        "내부 저장소의 이미지 파일만 삭제할 수 있습니다."
    );
    let name = path.file_name().unwrap().to_string_lossy();
    let (mut imports, mut captions) = indices(&lib.managed)?;
    imports.retain(|_, v| v.as_str() != Some(&name));
    captions.remove(name.as_ref());
    let meta: Vec<_> = ["imports.json", "image_captions.json", "imports.journal"]
        .into_iter()
        .map(|n| {
            let p = lib.managed.join(n);
            let bytes = if p.exists() {
                Some(fs::read(&p)?)
            } else {
                None
            };
            Ok((p, bytes))
        })
        .collect::<Result<_>>()?;
    let backup_root = lib.dir.join(".delete_backups");
    fs::create_dir_all(&backup_root)?;
    let backup = tempfile::tempdir_in(backup_root)?;
    let saved = backup.path().join("original");
    if fs::hard_link(&path, &saved).is_err() {
        fs::copy(&path, &saved)?;
    }
    let thumb = lib.thumbs.join(format!("{id}.jpg"));
    let saved_thumb = backup.path().join("thumbnail");
    let result = (|| -> Result<()> {
        if thumb.exists() {
            fs::rename(&thumb, &saved_thumb)?;
        }
        commit(&lib.managed, &imports, &captions)?;
        trash(&path)?;
        tx.execute("DELETE FROM images WHERE id=?", [id])?;
        tx.commit()?;
        Ok(())
    })();
    if let Err(e) = result {
        let restore = (|| -> Result<()> {
            if !path.exists() {
                fs::copy(&saved, &path)?;
            }
            if saved_thumb.exists() {
                fs::rename(&saved_thumb, &thumb)?;
            }
            for (p, bytes) in meta {
                match bytes {
                    Some(b) => atomic(&p, &b)?,
                    None => remove(&p)?,
                }
            }
            Ok(())
        })();
        if let Err(e2) = restore {
            let kept = backup.keep();
            bail!("{e}; 복원 오류 {e2}. 복구 파일 {}", kept.display());
        }
        return Err(e);
    }
    Ok(json!({"ok":true,"deleted":id,"path":path}))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deleting_a_copy_rolls_back_on_failure_and_preserves_external_original() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let lib = Library::new(&tmp.path().join("library"))?;
        staged(&lib)?;
        let src = tmp.path().join("source.png");
        fs::write(&src, b"source bytes")?;
        let stage = stage_import(&lib, &src, Some("cat"))?;
        let dest = ticket_target(&lib, &stage)?;
        let mut rec = crate::library::Record::empty(dest.clone())?;
        rec.thumbnail = vec![1, 2, 3];
        let id = lib.save(&rec, &["cat".into()], "", "test")?;
        finish_ticket(&stage)?;
        compact(&lib.managed)?;
        let index = fs::read(lib.managed.join("imports.json"))?;
        let lib_dir = &lib.dir;
        let result = delete_with(&lib, id, |p| {
            fs::remove_file(p)?;
            bail!("test trash failure")
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&dest)?, fs::read(&src)?);
        assert_eq!(fs::read(lib.managed.join("imports.json"))?, index);
        assert!(lib.thumbs.join(format!("{id}.jpg")).exists());
        assert_eq!(lib.snapshot()?.rows.len(), 1);
        lib.connect()?.execute_batch("CREATE TRIGGER block_delete BEFORE DELETE ON images BEGIN SELECT RAISE(ABORT,'test failure'); END;")?;
        assert!(delete_with(&lib, id, |p| Ok(fs::remove_file(p)?)).is_err());
        assert!(dest.exists());
        lib.connect()?.execute_batch("DROP TRIGGER block_delete;")?;
        delete_with(&lib, id, |p| {
            Ok(fs::rename(p, lib_dir.join("test-recycle-bin"))?)
        })?;
        assert!(src.exists() && !dest.exists());
        assert!(lib.snapshot()?.rows.is_empty());
        assert!(!lib.thumbs.join(format!("{id}.jpg")).exists());
        Ok(())
    }
}
