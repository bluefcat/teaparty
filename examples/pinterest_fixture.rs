//! Local HTTP fixture for the standalone browser userscript checks.
use std::{fs, path::Path};
use tiny_http::{Header, Method, Response, Server, StatusCode};
fn main() -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let server = Server::http(("127.0.0.1", 0)).map_err(|e| anyhow::anyhow!("{e}"))?;
    println!("http://{}/", server.server_addr());
    for mut req in server.incoming_requests() {
        let (code, mime, body) = match (req.method(), req.url()) {
            (&Method::Get, "/") => (
                200,
                "text/html; charset=utf-8",
                include_bytes!("../tests/pinterest_userscript_fixture.html").to_vec(),
            ),
            (&Method::Get, "/userscript.js") => {
                match fs::read(root.join("pinterest_to_teaparty.user.js")) {
                    Ok(s) => (200, "application/javascript", s),
                    Err(_) => (404, "text/plain", vec![]),
                }
            }
            (&Method::Post, "/api/upload_image") => {
                let value = |key: &'static str| {
                    req.headers()
                        .iter()
                        .find(|h| h.field.equiv(key))
                        .map(|h| h.value.as_str())
                };
                let second = value("X-File-Name") == Some("fixture-second.png");
                let headers = value("X-MORI-Token") == Some("userscript-test-token")
                    && (second || value("X-File-Name") == Some("fixture.png"));
                let mut data = Vec::new();
                std::io::Read::take(req.as_reader(), 1024).read_to_end(&mut data)?;
                let png = hex::decode(
                    "89504e470d0a1a0a0000000d4948445200000001000000010804000000b51c0c020000000b4944415478da63fcff1f0003030200efa345990000000049454e44ae426082",
                )?;
                if headers && data == png {
                    (
                        200,
                        "application/json",
                        serde_json::to_vec(&serde_json::json!({"ok":true,"queued":second}))?,
                    )
                } else {
                    (
                        400,
                        "application/json",
                        br#"{"error":"Fixture bytes or headers differ"}"#.to_vec(),
                    )
                }
            }
            _ => (404, "text/plain", vec![]),
        };
        let _ = req.respond(
            Response::from_data(body)
                .with_status_code(StatusCode(code))
                .with_header(Header::from_bytes("Content-Type", mime).unwrap())
                .with_header(Header::from_bytes("Cache-Control", "no-store").unwrap())
                .with_header(
                    Header::from_bytes(
                        "Content-Security-Policy",
                        "img-src data:; connect-src 'self'; script-src 'self' 'unsafe-inline'",
                    )
                    .unwrap(),
                ),
        );
    }
    Ok(())
}
use std::io::Read;
