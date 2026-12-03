use anyhow::{Context, Result, bail};
use std::{
    env,
    fs::OpenOptions,
    io::{Read, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use teaparty::{http::Http, service::Service};
fn project_root() -> Result<PathBuf> {
    if let Some(path) = env::var_os("TEAPARTY_ROOT") {
        return Ok(path.into());
    }
    let exe = env::current_exe()?;
    for dir in exe.ancestors().skip(1) {
        if dir.join("checkpoints").is_dir() && dir.join("image_library").is_dir() {
            return Ok(dir.into());
        }
    }
    Ok(env::current_dir()?)
}
fn run() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let mut port = 0u16;
    let mut browser = true;
    let mut tray = false;
    let mut log = None;
    let mut dir = None;
    while let Some(arg) = args.next() {
        match arg.to_str().unwrap_or("") {
            "--port" => {
                port = args
                    .next()
                    .context("--port requires a number")?
                    .to_string_lossy()
                    .parse()?
            }
            "--browser" => browser = true,
            "--no-browser" => browser = false,
            "--tray" => {
                tray = true;
                browser = false;
            }
            "--data-dir" => {
                dir = Some(PathBuf::from(
                    args.next().context("--data-dir requires a path")?,
                ))
            }
            "--log" => log = Some(PathBuf::from(args.next().context("--log requires a path")?)),
            "-h" | "--help" => {
                println!("teaparty [--port PORT] [--browser | --no-browser] [--data-dir PATH]");
                return Ok(());
            }
            _ => bail!("Unknown argument {}", arg.to_string_lossy()),
        }
    }
    let mut log = log
        .map(|p| OpenOptions::new().create(true).append(true).open(p))
        .transpose()?;
    #[cfg(windows)]
    if let Some(file) = &log {
        use std::os::windows::io::AsRawHandle;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetStdHandle(n: u32, h: *mut std::ffi::c_void) -> i32;
        }
        unsafe { SetStdHandle((-12i32) as u32, file.as_raw_handle()) };
    }
    let root = project_root()?;
    let server =
        tiny_http::Server::http(("127.0.0.1", port)).map_err(|e| anyhow::anyhow!("{e}"))?;
    let address = format!("http://{}/", server.server_addr());
    let app = Service::new(&dir.unwrap_or_else(|| root.join("data")), &root)?;
    let http = Arc::new(Http::new(app.clone()));
    let server = Arc::new(server);
    let done = Arc::new(AtomicBool::new(false));
    let stop = done.clone();
    ctrlc::set_handler(move || stop.store(true, Ordering::Release))?;
    if tray {
        let stop = done.clone();
        thread::spawn(move || {
            let _ = std::io::stdin().read(&mut [0; 1]);
            stop.store(true, Ordering::Release);
        });
    }
    if let Some(file) = &mut log {
        writeln!(file, "TEA PARTY · {address}")?;
    }
    println!("{address}");
    std::io::stdout().flush()?;
    if browser {
        let _ = open::that_detached(&address);
    }
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    match server.recv_timeout(Duration::from_millis(200)) {
                        Ok(Some(req)) => http.handle(req),
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
            });
        }
    });
    app.shutdown();
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        eprintln!("{e:#}");
        std::process::exit(1);
    }
}
