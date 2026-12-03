use anyhow::{Context, Result, ensure};
use image::{DynamicImage, ImageFormat, Rgb, RgbImage, imageops};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Cursor, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use teaparty::{
    imaging,
    library::{Library, Record},
};

struct Server {
    child: Child,
    url: String,
    token: String,
}
impl Server {
    fn start(dir: &Path, root: &Path) -> Result<Self> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_teaparty"))
            .args(["--port", "0", "--tray", "--data-dir"])
            .arg(dir)
            .env("TEAPARTY_ROOT", root)
            .env_remove("OPENAI_API_KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut url = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut url)?;
        let url = url.trim().to_owned();
        ensure!(
            url.starts_with("http://127.0.0.1:"),
            "server startup failed"
        );
        let html = ureq::get(&url).call()?.into_string()?;
        let token = html
            .split("name=\"mori-token\" content=\"")
            .nth(1)
            .context("token")?
            .split('"')
            .next()
            .unwrap()
            .into();
        Ok(Self { child, url, token })
    }
    fn req(&self, verb: &str, route: &str) -> ureq::Request {
        ureq::request(verb, &format!("{}api/{route}", self.url)).set("X-MORI-Token", &self.token)
    }
    fn post(&self, route: &str, p: Value) -> Result<Value> {
        Ok(self.req("POST", route).send_json(p)?.into_json()?)
    }
    fn get(&self, route: &str) -> Result<Value> {
        Ok(self.req("GET", route).call()?.into_json()?)
    }
    fn idle(&self) -> Result<Value> {
        let start = Instant::now();
        loop {
            let state = self.get("state")?;
            if state["scan"]["running"] == false {
                return Ok(state);
            }
            ensure!(start.elapsed().as_secs() < 90, "scan timeout {state}");
            thread::sleep(Duration::from_millis(40));
        }
    }
    fn stop(&mut self) -> Result<()> {
        drop(self.child.stdin.take());
        ensure!(self.child.wait()?.success(), "server exit");
        Ok(())
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}
fn pattern() -> RgbImage {
    RgbImage::from_fn(192, 200, |x, y| {
        Rgb([
            ((x * 3 + y / 8) % 256) as u8,
            ((y * 2 + x / 6) % 256) as u8,
            (((x / 13 + y / 15) % 2) * 230) as u8,
        ])
    })
}
#[test]
fn real_http_accepts_repeated_uploads_and_folder_imports() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().join("library");
    let src = temp.path().join("source");
    fs::create_dir(&src)?;
    fs::create_dir(&data)?;
    let checkpoint = temp.path().join("test.ckpt");
    fs::write(&checkpoint, b"not used for imported captions")?;
    fs::write(
        data.join("settings.json"),
        serde_json::to_vec(&json!({"checkpoint":checkpoint,"device":"cpu","use_json":true}))?,
    )?;
    let image = pattern();
    let mut buf = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(image.clone()).write_to(&mut buf, ImageFormat::Png)?;
    let bytes = Arc::new(buf.into_inner());
    fs::write(src.join("art.png"), bytes.as_slice())?;
    fs::write(
        src.join("image_captions.json"),
        br#"{"art.png":"blue_sky, cat"}"#,
    )?;
    let mut app = Server::start(&data, temp.path())?;
    assert!(matches!(
        ureq::get(&format!("{}api/state", app.url)).call(),
        Err(ureq::Error::Status(403, _))
    ));
    assert!(matches!(
        ureq::post(&format!("{}api/stop?token={}", app.url, app.token)).call(),
        Err(ureq::Error::Status(403, _))
    ));
    for _ in 0..2 {
        app.post("scan", json!({"folder":src}))?;
    }
    assert_eq!(app.idle()?["total"], 2);
    let r = app.post("search", json!({"query":"Blue_Sky,cat"}))?;
    assert_eq!(r["total"], 2);
    let rows = r["images"].as_array().unwrap();
    assert_ne!(rows[0]["path"], rows[1]["path"]);
    let id = rows[0]["id"].as_i64().unwrap();
    let digest = rows[0]["hash"].as_str().context("PDQ missing")?;
    assert_eq!(digest.len(), 64);
    let duplicates = app.post("search", json!({"digest":digest}))?;
    assert_eq!(duplicates["duplicate_count"], 1);
    let detail = app.get(&format!("detail?id={id}"))?;
    assert_eq!(detail["similar"][0]["similarity"], 100);
    let updated = app.post(
        "edit_tags",
        json!({"id":id,"add":["manual_tag"],"remove":["cat"]}),
    )?;
    let tags = updated["image"]["tags"].as_array().unwrap();
    assert!(tags.contains(&json!("manual tag")) && !tags.contains(&json!("cat")));
    let export = app.get("export")?;
    assert!(
        export
            .as_object()
            .unwrap()
            .values()
            .any(|v| v.as_str().unwrap().contains("manual tag"))
    );
    let color = app.post(
        "search",
        json!({"points":[{"x":0,"y":0,"rgb":[15,15,0]}],"tolerance":80}),
    )?;
    assert_eq!(color["total"], 2);
    let mut raw = Vec::new();
    ureq::get(&format!(
        "{}api/media/{id}?token={}&full=1",
        app.url, app.token
    ))
    .call()?
    .into_reader()
    .read_to_end(&mut raw)?;
    assert_eq!(
        image::load_from_memory(&raw)?.into_rgb8().dimensions(),
        image.dimensions()
    );
    let invalid = app
        .req("POST", "upload_image")
        .set("X-File-Name", "empty.png")
        .send_bytes(b"invalid");
    assert!(matches!(invalid, Err(ureq::Error::Status(400, _))));
    // Two concurrent requests for identical bytes and filename must produce separate durable tickets.
    fs::write(
        data.join("managed_images/image_captions.json"),
        br#"{"again.png":"upload","again (1).png":"upload"}"#,
    )?;
    thread::scope(|scope| -> Result<()> {
        let mut threads = Vec::new();
        for _ in 0..2 {
            let req = app
                .req("POST", "upload_image")
                .set("X-File-Name", "again.png");
            let b = bytes.clone();
            threads.push(
                scope.spawn(move || -> Result<Value> { Ok(req.send_bytes(&b)?.into_json()?) }),
            );
        }
        for h in threads {
            let v = h.join().unwrap()?;
            assert_eq!(v["duplicate"], false);
        }
        Ok(())
    })?;
    let state = app.idle()?;
    assert_eq!(state["total"], 4);
    assert_eq!(state["errors"].as_array().unwrap().len(), 0);
    assert_eq!(app.post("search", json!({"query":"upload"}))?["total"], 2);
    assert!(!data.join("managed_images/content_hashes.json").exists());
    let result = app.post(
        "settings",
        json!({"api_key":"session-test-key","threshold":0.65}),
    )?;
    assert_eq!(result["key_configured"], true);
    assert!(!fs::read_to_string(data.join("settings.json"))?.contains("session-test-key"));
    app.stop()?;
    // Simulate a crash after one managed copy was published and another committed.
    let lib = Library::new(&data)?;
    let pending = teaparty::storage::stage(&lib, "resume.png", &bytes)?;
    let target = teaparty::storage::ticket_target(&lib, &pending)?;
    fs::write(
        lib.managed.join("image_captions.json"),
        br#"{"resume.png":"resumed"}"#,
    )?;
    let earlier = teaparty::storage::stage(&lib, "again.png", &bytes)?;
    fs::write(earlier.with_extension("destination"), "again.png")?;
    drop(lib);
    let mut again = Server::start(&data, temp.path())?;
    assert_eq!(again.idle()?["total"], 5);
    assert_eq!(
        again.post("search", json!({"query":"resumed"}))?["total"],
        1
    );
    assert!(target.exists() && !pending.exists() && !earlier.exists());
    assert_eq!(again.get("state")?["key_configured"], false);
    assert_eq!(
        again.post("search", json!({"query":"manual tag"}))?["total"],
        1
    );
    assert_eq!(again.post("search", json!({"digest":digest}))?["total"], 5);
    again.stop()?;
    Ok(())
}
#[test]
fn pdq_handles_resize_low_quality_and_existing_schema() -> Result<()> {
    // Full-resolution RGB vector in Meta ThreatExchange's PDQSignal.get_examples (bridge-mods/aaa-orig.jpg).
    let bridge = image::load_from_memory(include_bytes!("fixtures/pdq-bridge.jpg"))?.to_rgb8();
    let reference = imaging::pdq(&bridge)?;
    assert_eq!(reference.quality, 100);
    assert_eq!(
        hex::encode(reference.bytes),
        "f8f8f0cee0f4a84f06370a22038f63f0b36e2ed596621e1d33e6b39c4e9c9b22"
    );
    let image = bridge;
    let a = reference;
    let scaled = imageops::resize(
        &image,
        image.width() / 2,
        image.height() / 2,
        imageops::FilterType::Lanczos3,
    );
    let bytes = imaging::jpeg(&scaled, scaled.width(), scaled.height(), 76)?;
    let b = imaging::pdq(&image::load_from_memory(&bytes)?.to_rgb8())?;
    assert!(
        a.matches(&b),
        "distance {} quality {} {}",
        a.distance(&b),
        a.quality,
        b.quality
    );
    let flat = imaging::pdq(&RgbImage::from_pixel(64, 64, Rgb([90, 90, 90])))?;
    assert_eq!(flat.quality, 0);
    assert!(!flat.matches(&flat));
    let temp = tempfile::tempdir()?;
    let db = rusqlite::Connection::open(temp.path().join("library.sqlite3"))?;
    db.execute_batch("CREATE TABLE images(id INTEGER PRIMARY KEY,path TEXT UNIQUE NOT NULL,mtime INTEGER,size INTEGER,hash TEXT,width INTEGER,height INTEGER,colors TEXT,grid TEXT,status TEXT,error TEXT,signature TEXT);")?;
    db.execute(
        "INSERT INTO images(id,path,hash) VALUES(7,'prior.png',?)",
        ["a".repeat(64)],
    )?;
    drop(db);
    let lib = Library::new(temp.path())?;
    assert!(lib.snapshot()?.rows[0].hash.is_none());
    let path: PathBuf = lib.managed.join("new.png");
    image.save(&path)?;
    let mut record = Record::empty(path)?;
    record.pdq = Some(a);
    assert_eq!(lib.save(&record, &[], "", "")?, 8);
    Ok(())
}
