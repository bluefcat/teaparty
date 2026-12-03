use crate::{
    imaging,
    library::{self, Library, Record},
    model::{self, Settings, Tagger},
    storage,
};
use anyhow::{Context, Result, ensure};
use image::RgbImage;
use parking_lot::{Condvar, Mutex, RwLock};
use rayon::prelude::*;
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Instant,
};

enum Job {
    Folder(PathBuf),
    Upload(PathBuf),
}
struct Queue {
    jobs: VecDeque<Job>,
    running: bool,
    closing: bool,
    started: Instant,
    last_progress: Option<(usize, Instant)>,
    samples: VecDeque<f64>,
    observations: usize,
    scan: Value,
    events: VecDeque<Value>,
    errors: VecDeque<String>,
}
impl Queue {
    fn tick(&mut self) {
        self.scan["revision"] = json!(self.scan["revision"].as_u64().unwrap_or(0) + 1);
    }
    fn event(&mut self, kind: &str, note: &str) {
        if self.events.len() == 300 {
            self.events.pop_front();
        }
        self.events.push_back(json!({"time":chrono::Local::now().format("%H:%M:%S").to_string(),"type":kind,"name":kind.replace('_'," "),"message":note.chars().take(350).collect::<String>()}));
        self.tick();
    }
}
pub struct Service {
    pub lib: Library,
    pub root: PathBuf,
    pub config: RwLock<(Settings, String)>,
    queue: Mutex<Queue>,
    wake: Condvar,
    cancel: AtomicBool,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
    maintenance: Mutex<Option<thread::JoinHandle<()>>>,
    pub token: String,
    pub seed: u64,
    _instance: fs::File,
}
impl Service {
    pub fn new(dir: &Path, root: &Path) -> Result<Arc<Self>> {
        fs::create_dir_all(dir)?;
        // The worker owns the durable upload queue for this library.
        let guard = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(".server.lock"))?;
        guard
            .try_lock()
            .context("이 라이브러리의 서버가 이미 실행 중입니다.")?;
        let lib = Library::new(dir)?;
        storage::migrate_layout(&lib)?;
        let pending = storage::staged(&lib)?;
        let settings = Settings::read(&lib.dir, root)?;
        let q = Queue {
            jobs: pending.into_iter().map(Job::Upload).collect(),
            running: false,
            closing: false,
            started: Instant::now(),
            last_progress: None,
            samples: VecDeque::new(),
            observations: 0,
            scan: json!({"phase":"idle","status":"준비됨","completed":0,"total":0,"elapsed":0,"remaining":null,"device":"장치 확인 전","batch":"자동","summary":"","folder":"","revision":0}),
            events: VecDeque::new(),
            errors: VecDeque::new(),
        };
        let service = Arc::new(Self {
            lib,
            root: root.to_owned(),
            config: RwLock::new((
                settings,
                std::env::var("OPENAI_API_KEY").unwrap_or_default(),
            )),
            queue: Mutex::new(q),
            wake: Condvar::new(),
            cancel: AtomicBool::new(false),
            worker: Mutex::default(),
            maintenance: Mutex::default(),
            token: format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            ),
            seed: uuid::Uuid::new_v4().as_u128() as u64,
            _instance: guard,
        });
        let clone = service.clone();
        *service.worker.lock() = Some(thread::spawn(move || clone.run()));
        let clone = service.clone();
        *service.maintenance.lock() = Some(thread::spawn(move || {
            if let Err(e) = clone.lib.upgrade_colors() {
                clone.error(&e.to_string());
            }
        }));
        Ok(service)
    }
    pub fn state(&self) -> Result<Value> {
        let total: i64 = self
            .lib
            .connect()?
            .query_row("SELECT COUNT(*) FROM images", [], |r| r.get(0))?;
        let (settings, key) = &*self.config.read();
        let q = self.queue.lock();
        let mut scan = q.scan.clone();
        scan["running"] = json!(q.running || !q.jobs.is_empty());
        let images = q
            .jobs
            .iter()
            .filter(|j| matches!(j, Job::Upload(_)))
            .count();
        scan["queued_images"] = json!(images);
        scan["queued_folders"] = json!(q.jobs.len() - images);
        if q.running {
            scan["elapsed"] = json!(q.started.elapsed().as_secs_f32());
        }
        Ok(
            json!({"total":total,"settings":settings,"key_configured":!key.is_empty(),"scan":scan,"events":q.events.iter().skip(q.events.len().saturating_sub(90)).collect::<Vec<_>>(),"errors":q.errors.iter().skip(q.errors.len().saturating_sub(35)).collect::<Vec<_>>()}),
        )
    }
    pub fn settings(&self, v: &Value) -> Result<Value> {
        let mut cfg = self.config.write();
        cfg.0 = cfg.0.update(&self.lib.dir, v)?;
        if let Some(key) = v["api_key"].as_str().filter(|k| !k.is_empty()) {
            cfg.1 = key.trim().into();
        }
        Ok(json!({"settings":cfg.0,"key_configured":!cfg.1.is_empty()}))
    }
    fn enqueue(&self, job: Job) -> Result<Value> {
        let mut q = self.queue.lock();
        ensure!(!q.closing, "서버를 종료하는 중입니다.");
        let queued = q.running || !q.jobs.is_empty();
        if !queued {
            q.events.clear();
            q.errors.clear();
            q.scan["phase"] = json!("preparing");
            q.scan["summary"] = json!("");
        }
        q.jobs.push_back(job);
        q.tick();
        self.wake.notify_one();
        Ok(json!({"ok":true,"folder":self.lib.managed,"queued":queued,"duplicate":false}))
    }
    pub fn upload(&self, name: &str, data: &[u8]) -> Result<Value> {
        let path = storage::stage(&self.lib, name, data)?;
        self.enqueue(Job::Upload(path))
    }
    pub fn scan(&self, path: &Path) -> Result<Value> {
        self.enqueue(Job::Folder(storage::folder(&self.lib, path)?))
    }
    pub fn stop(&self) {
        let mut q = self.queue.lock();
        if q.running {
            self.cancel.store(true, Ordering::Release);
            q.scan["status"] = json!("현재 배치 작업을 마치고 중단합니다.");
            q.tick();
        }
    }
    pub fn shutdown(&self) {
        {
            let mut q = self.queue.lock();
            q.closing = true;
            self.cancel.store(true, Ordering::Release);
            self.wake.notify_one();
        }
        if let Some(h) = self.worker.lock().take() {
            let _ = h.join();
        }
        if let Some(h) = self.maintenance.lock().take() {
            let _ = h.join();
        }
    }
    pub fn delete(&self, id: i64) -> Result<Value> {
        let q = self.queue.lock();
        ensure!(
            !q.running && q.jobs.is_empty(),
            "이미지 분석이 완료된 후 삭제해 주세요."
        );
        storage::delete(&self.lib, id)
    }
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }
    fn event(&self, kind: &str, note: &str) {
        let mut q = self.queue.lock();
        if matches!(kind, "batch_probe" | "inference_start") {
            q.scan["status"] = json!(note);
        }
        if kind == "batch_selected" {
            q.scan["batch"] = json!(note);
        }
        q.event(kind, note);
    }
    fn error(&self, text: &str) {
        let mut q = self.queue.lock();
        if q.errors.len() == 120 {
            q.errors.pop_front();
        }
        q.errors.push_back(text.into());
        q.event("file_error", text);
        eprintln!("{text}");
    }
    fn progress(&self, done: usize, total: usize, name: &str, started: Instant) {
        let mut q = self.queue.lock();
        q.scan["completed"] = json!(done);
        q.scan["total"] = json!(total);
        q.scan["status"] = json!(name);
        let (previous, when) = q.last_progress.unwrap_or((0, started));
        if done > previous {
            if q.samples.len() == 20 {
                q.samples.pop_front();
            }
            q.samples
                .push_back(when.elapsed().as_secs_f64() / (done - previous) as f64);
            q.observations += 1;
            q.last_progress = Some((done, Instant::now()));
        }
        let skip = usize::from((3..=20).contains(&q.observations));
        let n = q.samples.len().saturating_sub(skip);
        q.scan["remaining"] = if done == total {
            json!(0)
        } else if n > 0 {
            json!(q.samples.iter().skip(skip).sum::<f64>() / n as f64 * (total - done) as f64)
        } else {
            Value::Null
        };
        q.tick();
    }
    fn run(&self) {
        let mut model = None;
        loop {
            let job = {
                let mut q = self.queue.lock();
                while !q.closing && q.jobs.is_empty() {
                    self.wake.wait(&mut q);
                }
                if q.closing {
                    return;
                }
                let job = q.jobs.pop_front().unwrap();
                q.running = true;
                q.started = Instant::now();
                q.last_progress = None;
                q.samples.clear();
                q.observations = 0;
                self.cancel.store(false, Ordering::Release);
                let (phase, name) = match &job {
                    Job::Folder(p) => ("copying", p.display().to_string()),
                    Job::Upload(p) => (
                        "preparing",
                        p.file_name()
                            .unwrap()
                            .to_string_lossy()
                            .split_once('-')
                            .map(|(_, n)| n.to_owned())
                            .unwrap_or_default(),
                    ),
                };
                q.scan["phase"] = json!(phase);
                q.scan["folder"] = json!(name);
                q.scan["status"] = json!("이미지를 준비하고 있습니다.");
                q.scan["completed"] = json!(0);
                q.scan["total"] = Value::Null;
                q.scan["summary"] = json!("");
                q.scan["remaining"] = Value::Null;
                q.scan["device"] = json!("분석 준비 중");
                q.scan["batch"] = json!("자동");
                q.tick();
                job
            };
            let settings = self.config.read().0.clone();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.process(&job, &settings, &mut model)
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("이미지 분석 작업을 완료할 수 없습니다.")));
            if let Err(e) = &result {
                self.error(&format!("{e:#}"));
            }
            let mut q = self.queue.lock();
            q.running = false;
            q.scan["phase"] = json!("finished");
            q.scan["elapsed"] = json!(q.started.elapsed().as_secs_f32());
            q.scan["remaining"] = Value::Null;
            q.scan["summary"] = json!(if self.cancelled() {
                "중단됨"
            } else if result.is_err() {
                "분석 실패"
            } else {
                "분석 완료"
            });
            match result {
                Ok((processed, errors)) => {
                    let msg = format!("처리 {processed} · 오류 {errors}");
                    q.scan["status"] = json!(msg);
                    q.event("complete", &msg);
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    q.scan["status"] = json!(msg);
                    q.event("scan_error", &msg);
                }
            }
        }
    }
    fn process(
        &self,
        job: &Job,
        settings: &Settings,
        cache: &mut Option<Tagger>,
    ) -> Result<(usize, usize)> {
        self.lib.connect()?.execute(
            "INSERT OR IGNORE INTO folders VALUES(?)",
            [self.lib.managed.to_string_lossy()],
        )?;
        let mut imported = false;
        let mut upload = None;
        let mut tickets = HashMap::new();
        let sources = match job {
            Job::Upload(stage) => {
                let existing = stage.with_extension("destination").exists();
                let path = storage::ticket_target(&self.lib, stage)?;
                if existing
                    && self
                        .lib
                        .connect()?
                        .query_row(
                            "SELECT id FROM images WHERE path=?",
                            [path.to_string_lossy()],
                            |r| r.get::<_, i64>(0),
                        )
                        .optional()?
                        .is_some()
                {
                    storage::finish_ticket(stage)?;
                    self.progress(1, 1, "등록 완료", Instant::now());
                    return Ok((1, 0));
                }
                tickets.insert(path.clone(), stage.clone());
                upload = Some(stage);
                vec![path]
            }
            Job::Folder(dir) => {
                imported = true;
                let (paths, errors) = storage::files(dir, || self.cancelled())?;
                for e in errors {
                    self.error(&e);
                }
                paths
            }
        };
        self.queue.lock().scan["phase"] = json!("analyzing");
        let start = Instant::now();
        let total = sources.len();
        let (mut done, mut errors) = (0, 0);
        self.progress(0, total, "이미지 분석 준비", start);
        let mut captions: HashMap<PathBuf, Value> = HashMap::new();
        let mut batch = settings
            .batch_size
            .as_u64()
            .map(|v| v.clamp(1, 128) as usize);
        let mut load_error = None;
        let mut index = 0;
        while index < total && !self.cancelled() {
            let end = (index + batch.unwrap_or(1)).min(total);
            let mut items = Vec::new();
            for src in &sources[index..end] {
                let parent = src.parent().unwrap();
                if !captions.contains_key(parent) {
                    captions.insert(
                        parent.into(),
                        library::read_json(&parent.join("image_captions.json"))?,
                    );
                }
                let source_caption = captions[parent]
                    .get(src.file_name().unwrap().to_string_lossy().as_ref())
                    .and_then(Value::as_str);
                let recovered = upload
                    .map(|stage| storage::staged_caption(stage))
                    .transpose()?
                    .flatten();
                let caption = recovered.as_deref().or(source_caption);
                let dest = if imported {
                    match storage::stage_import(&self.lib, src, caption) {
                        Ok(ticket) => {
                            let dest = storage::ticket_target(&self.lib, &ticket)?;
                            tickets.insert(dest.clone(), ticket);
                            dest
                        }
                        Err(e) => {
                            self.error(&format!("{} · {e:#}", src.display()));
                            errors += 1;
                            done += 1;
                            continue;
                        }
                    }
                } else {
                    src.clone()
                };
                let tags = caption
                    .filter(|_| settings.use_json)
                    .map(|s| s.split(',').map(library::normalize).collect());
                items.push((dest, tags));
            }
            let prepared: Vec<_> = items
                .into_par_iter()
                .map(|(path, tags): (_, Option<Vec<String>>)| {
                    let result = prepare(&path, settings.input_size(), tags.is_none());
                    (path, tags, result)
                })
                .collect();
            let mut batch_items = Vec::new();
            for (path, tags, item) in prepared {
                match item {
                    Ok((rec, input)) => batch_items.push((rec, input, tags)),
                    Err(e) => {
                        errors += 1;
                        done += 1;
                        let msg = format!("{e:#}");
                        self.error(&format!("{} · {msg}", path.display()));
                        if let Ok(rec) = Record::empty(path) {
                            self.lib.save(&rec, &[], &msg, &settings.model_key())?;
                            if let Some(ticket) = tickets.remove(&rec.path) {
                                storage::finish_ticket(&ticket)?;
                            }
                        }
                    }
                }
            }
            let inputs: Vec<&[f32]> = batch_items
                .iter()
                .filter(|(_, _, tags)| tags.is_none())
                .map(|(_, x, _)| x.as_slice())
                .collect();
            let mut predictions = VecDeque::new();
            if !inputs.is_empty() {
                if cache.as_ref().is_none_or(|m| m.key != settings.model_key())
                    && load_error.is_none()
                {
                    *cache = None;
                    match Tagger::load(settings, &self.root) {
                        Ok(m) => *cache = Some(m),
                        Err(e) => load_error = Some(format!("{e:#}")),
                    }
                }
                if let Some(m) = cache {
                    let device = if m.gpu { "GPU" } else { "CPU" };
                    self.queue.lock().scan["device"] = json!(device);
                    if batch.is_none() {
                        batch = Some(m.tune(
                            inputs[0],
                            total - index,
                            || self.cancelled(),
                            |k, n| self.event(k, &n),
                        ));
                    }
                    let mut offset = 0;
                    while offset < inputs.len() {
                        let count = batch.unwrap_or(1).min(inputs.len() - offset);
                        self.queue.lock().scan["batch"] = json!(format!("실제 {count}장"));
                        self.event("inference_start", &format!("{device} · {count}장 추론 중"));
                        let now = Instant::now();
                        match m.predict(&inputs[offset..offset + count], settings.threshold) {
                            Ok(tags) => {
                                predictions.extend(tags.into_iter().map(Ok));
                                offset += count;
                                self.event(
                                    "inference_complete",
                                    &format!("{count}장 · {:.2}초", now.elapsed().as_secs_f32()),
                                );
                            }
                            Err(e) if count > 1 => {
                                batch = Some(count / 2);
                                self.event(
                                    "batch_reduced",
                                    &format!("{count} → {} · {e}", count / 2),
                                );
                            }
                            Err(e) => {
                                predictions.push_back(Err(format!("{e:#}")));
                                offset += 1;
                            }
                        }
                    }
                } else {
                    for _ in &inputs {
                        predictions.push_back(Err(load_error.clone().unwrap_or_default()));
                    }
                }
            }
            for (rec, _, tags) in batch_items {
                let (tags, error) = match tags
                    .map(Ok)
                    .unwrap_or_else(|| predictions.pop_front().unwrap())
                {
                    Ok(t) => (t, String::new()),
                    Err(e) => (vec![], e),
                };
                if !error.is_empty() {
                    errors += 1;
                    self.error(&format!("{} · {error}", rec.path.display()));
                }
                self.lib.save(&rec, &tags, &error, &settings.model_key())?;
                if let Some(ticket) = tickets.remove(&rec.path) {
                    storage::finish_ticket(&ticket)?;
                }
                done += 1;
                self.progress(
                    done,
                    total,
                    &rec.path.file_name().unwrap().to_string_lossy(),
                    start,
                );
            }
            index = end;
        }
        if imported || upload.is_some() {
            storage::compact(&self.lib.managed)?;
        }
        if done == 0 && self.cancelled() && !self.queue.lock().closing {
            for (path, ticket) in tickets {
                if path.exists() {
                    fs::remove_file(path)?;
                }
                storage::finish_ticket(&ticket)?;
            }
        }
        self.progress(done, total, "분석 완료", start);
        Ok((done, errors))
    }
}
fn prepare(path: &Path, size: u32, need_input: bool) -> Result<(Record, Vec<f32>)> {
    let mut rec = Record::empty(path.into())?;
    let image: RgbImage = imaging::read_rgb(path)?;
    rec.width = image.width();
    rec.height = image.height();
    rec.pdq = Some(imaging::pdq(&image)?);
    let (colors, grid) = imaging::colors(&image);
    rec.colors = json!(colors);
    rec.grid = grid;
    rec.thumbnail = imaging::jpeg(&image, 400, 600, 85)?;
    let input = if need_input {
        model::input(&image, size)
    } else {
        vec![]
    };
    Ok((rec, input))
}
