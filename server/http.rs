use crate::{imaging, library, search, service::Service, storage};
use anyhow::{Context, Result, ensure};
use lru::LruCache;
use parking_lot::Mutex;
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    io::Read,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
};
use subtle::ConstantTimeEq;
use tiny_http::{Header, Method, Request, Response, StatusCode};

const PAGE: &str = include_str!("../image_library/web_assets/index.html");
const CSS: &str = include_str!("../image_library/web_assets/style.css");
const JS: &str = include_str!("../image_library/web_assets/app.js");
struct Reply {
    bytes: Vec<u8>,
    mime: &'static str,
    code: u16,
    export: bool,
}
impl Reply {
    fn data(data: impl Into<Vec<u8>>, mime: &'static str) -> Self {
        Self {
            bytes: data.into(),
            mime,
            code: 200,
            export: false,
        }
    }
    fn json(value: Value) -> Self {
        Self::data(
            serde_json::to_vec(&value).unwrap(),
            "application/json; charset=utf-8",
        )
    }
    fn error(code: u16, msg: &str) -> Self {
        Self {
            code,
            ..Self::json(json!({"error":msg}))
        }
    }
}
type MediaKey = (i64, bool, i64, i64, PathBuf);
pub struct Http {
    pub service: Arc<Service>,
    page: String,
    media: Mutex<LruCache<MediaKey, Vec<u8>>>,
}
impl Http {
    pub fn new(service: Arc<Service>) -> Self {
        let mut page = PAGE.replace("%%MORI_TOKEN%%", &service.token);
        for (path, text) in [("style.css", CSS), ("app.js", JS)] {
            let mut h = DefaultHasher::new();
            text.hash(&mut h);
            page = page.replace(
                &format!("\"/{path}\""),
                &format!("\"/{path}?v={:x}\"", h.finish()),
            );
        }
        Self {
            service,
            page,
            media: Mutex::new(LruCache::new(NonZeroUsize::new(100).unwrap())),
        }
    }
    fn media(&self, id: i64, full: bool) -> Result<Vec<u8>> {
        let path = self.service.lib.path(id)?;
        let thumb = self.service.lib.thumbs.join(format!("{id}.jpg"));
        let selected = if !full && thumb.is_file() {
            &thumb
        } else {
            &path
        };
        let stamp = imaging::stamp(selected)?;
        let key = (id, full, stamp.0, stamp.1, selected.clone());
        if let Some(v) = self.media.lock().get(&key) {
            return Ok(v.clone());
        }
        let image = imaging::read_rgb(selected).or_else(|e| {
            if selected != &path {
                imaging::read_rgb(&path)
            } else {
                Err(e)
            }
        })?;
        let data = if full {
            imaging::jpeg(&image, 1900, 1900, 89)?
        } else {
            imaging::jpeg(&image, 560, 850, 83)?
        };
        self.media.lock().put(key, data.clone());
        Ok(data)
    }
    fn route(&self, req: &mut Request) -> Result<Reply> {
        let (path, query) = req.url().split_once('?').unwrap_or((req.url(), ""));
        let path = path.to_owned();
        let query: HashMap<String, String> = url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
        if req.method() == &Method::Get {
            match path.as_str() {
                "/" => {
                    return Ok(Reply::data(
                        self.page.as_bytes(),
                        "text/html; charset=utf-8",
                    ));
                }
                "/style.css" => return Ok(Reply::data(CSS, "text/css; charset=utf-8")),
                "/app.js" => return Ok(Reply::data(JS, "application/javascript; charset=utf-8")),
                _ => {}
            }
        }
        if !path.starts_with("/api/") {
            return Ok(Reply::error(404, "찾을 수 없습니다."));
        }
        let header = |name: &'static str| {
            req.headers()
                .iter()
                .find(|h| h.field.equiv(name))
                .map(|h| h.value.as_str())
        };
        let token = header("X-MORI-Token")
            .or_else(|| {
                if req.method() == &Method::Get && path.starts_with("/api/media/") {
                    query.get("token").map(String::as_str)
                } else {
                    None
                }
            })
            .unwrap_or("");
        if !bool::from(token.as_bytes().ct_eq(self.service.token.as_bytes())) {
            return Ok(Reply::error(403, "접근 권한이 없습니다."));
        }
        let app = &self.service;
        if req.method() == &Method::Get {
            return Ok(match path.as_str() {
                "/api/state" => Reply::json(app.state()?),
                "/api/detail" => {
                    let id = query
                        .get("id")
                        .context("이미지 ID가 필요합니다.")?
                        .parse()?;
                    app.lib.path(id)?;
                    Reply::json(app.lib.snapshot()?.detail(id)?)
                }
                "/api/export" => Reply {
                    export: true,
                    ..Reply::data(
                        serde_json::to_vec_pretty(&app.lib.export()?)?,
                        "application/json; charset=utf-8",
                    )
                },
                _ if path.starts_with("/api/media/") => Reply::data(
                    self.media(
                        path[11..].parse()?,
                        query.get("full").is_some_and(|v| v == "1"),
                    )?,
                    "image/jpeg",
                ),
                _ => Reply::error(404, "찾을 수 없습니다."),
            });
        }
        if req.method() != &Method::Post {
            return Ok(Reply::error(405, "지원하지 않는 요청입니다."));
        }
        let upload = path == "/api/upload_image";
        let limit = if upload {
            storage::MAX_UPLOAD
        } else {
            1_000_000
        };
        ensure!(
            req.body_length().is_none_or(|n| n <= limit),
            "요청 크기가 너무 큽니다."
        );
        let name = header("X-File-Name")
            .map(|s| percent_decode_str(s).decode_utf8().map(|v| v.into_owned()))
            .transpose()?
            .unwrap_or_default();
        let mut bytes = Vec::with_capacity(req.body_length().unwrap_or(0));
        req.as_reader()
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= limit, "요청 크기가 너무 큽니다.");
        if upload {
            return Ok(Reply::json(app.upload(&name, &bytes)?));
        }
        let v: Value = if bytes.is_empty() {
            json!({})
        } else {
            serde_json::from_slice(&bytes)?
        };
        let id = || v["id"].as_i64().context("이미지 ID가 필요합니다.");
        let result = match path.as_str() {
            "/api/search" => {
                let cfg = app.config.read().clone();
                search::search(&app.lib, &v, &cfg.0, &cfg.1, app.seed)?
            }
            "/api/edit_tags" => app.lib.edit(
                id()?,
                &library::tag_list(&v["add"])?,
                &library::tag_list(&v["remove"])?,
            )?,
            "/api/delete" => {
                let id = id()?;
                let result = app.delete(id)?;
                let mut cache = self.media.lock();
                let keys: Vec<_> = cache
                    .iter()
                    .filter(|(key, _)| key.0 == id)
                    .map(|(key, _)| key.clone())
                    .collect();
                for key in keys {
                    cache.pop(&key);
                }
                result
            }
            "/api/settings" => app.settings(&v)?,
            "/api/choose_folder" => {
                json!({"folder":rfd::FileDialog::new().set_title("TEA PARTY · 이미지 폴더 선택").pick_folder().unwrap_or_default()})
            }
            "/api/scan" => app.scan(Path::new(
                v["folder"].as_str().context("폴더가 필요합니다.")?,
            ))?,
            "/api/stop" => {
                app.stop();
                json!({"ok":true})
            }
            "/api/open" => {
                let path = app.lib.path(id()?)?;
                ensure!(path.is_file(), "원본 이미지가 존재하지 않습니다.");
                if v["reveal"].as_bool().unwrap_or(false) {
                    reveal(&path)?;
                } else {
                    open::that_detached(&path)?;
                }
                json!({"ok":true})
            }
            _ => return Ok(Reply::error(404, "찾을 수 없습니다.")),
        };
        Ok(Reply::json(result))
    }
    pub fn handle(&self, mut request: Request) {
        let reply = match self.route(&mut request) {
            Ok(v) => v,
            Err(e) => {
                let missing = e.chain().any(|e| {
                    e.downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                }) || e.to_string().contains("라이브러리에 없습니다");
                Reply::error(if missing { 404 } else { 400 }, &format!("{e:#}"))
            }
        };
        let route = request.url().split('?').next().unwrap_or("");
        if route != "/api/state" && !route.starts_with("/api/media/") {
            eprintln!(
                "[{}] \"{} {} HTTP/1.1\" {}",
                chrono::Local::now().format("%H:%M:%S"),
                request.method(),
                route,
                reply.code
            );
        }
        let cache =
            if reply.mime.starts_with("application/json") || reply.mime.starts_with("text/html") {
                "no-store"
            } else {
                "private, max-age=900"
            };
        let mut response =
            Response::from_data(reply.bytes).with_status_code(StatusCode(reply.code));
        for (name, value) in [
            ("Content-Type", reply.mime),
            ("Cache-Control", cache),
            ("X-Content-Type-Options", "nosniff"),
            ("X-Frame-Options", "DENY"),
            ("Referrer-Policy", "no-referrer"),
            (
                "Content-Security-Policy",
                "default-src 'self'; img-src 'self' data:; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; object-src 'none'; base-uri 'none'",
            ),
        ] {
            response.add_header(Header::from_bytes(name, value).unwrap());
        }
        if reply.export {
            response.add_header(
                Header::from_bytes(
                    "Content-Disposition",
                    "attachment; filename=\"image_captions.json\"",
                )
                .unwrap(),
            );
        }
        let _ = request.respond(response);
    }
}
fn reveal(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()?;
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        open::that_detached(path.parent().context("폴더를 찾을 수 없습니다.")?)?;
    }
    Ok(())
}
