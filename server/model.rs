use crate::{
    checkpoint, imaging,
    library::{atomic, read_json},
};
use anyhow::{Context, Result, ensure};
use image::{
    RgbImage,
    imageops::{self, FilterType},
};
use ort::{
    execution_providers::{CUDAExecutionProvider, ExecutionProvider},
    session::Session,
    value::Tensor,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Instant,
};

#[derive(Clone, Serialize, Deserialize)]
pub struct Settings {
    pub checkpoint: PathBuf,
    pub architecture: String,
    pub threshold: f32,
    pub device: String,
    pub batch_size: Value,
    pub base_url: String,
    pub api_model: String,
    pub use_json: bool,
}
impl Settings {
    pub fn read(dir: &Path, root: &Path) -> Result<Self> {
        let default = "ml_caformer_m36_dec-5-97527.ckpt";
        let mut s = json!({"checkpoint":root.join("checkpoints").join(default),"architecture":"caformer_m36","threshold":0.7,"device":"auto","batch_size":"auto","base_url":"https://api.openai.com/v1","api_model":"","use_json":false});
        if let Ok(Value::Object(saved)) = read_json(&dir.join("settings.json")) {
            for (k, v) in saved {
                if s.get(&k).is_some() {
                    s[k] = v;
                }
            }
        }
        let mut values: Self = serde_json::from_value(s)?;
        if !values.checkpoint.is_file() {
            let name = values.checkpoint.file_name().unwrap_or_default();
            if name == default
                || values
                    .checkpoint
                    .components()
                    .any(|p| p.as_os_str().eq_ignore_ascii_case("ml-danbooru"))
            {
                if let Some(p) = [root.join("checkpoints").join(name), root.join(name)]
                    .into_iter()
                    .find(|p| p.is_file())
                {
                    values.checkpoint = p;
                }
            }
        }
        Ok(values)
    }
    pub fn update(&self, dir: &Path, payload: &Value) -> Result<Self> {
        let mut v = serde_json::to_value(self)?;
        for (k, value) in payload
            .as_object()
            .context("설정 형식이 올바르지 않습니다.")?
        {
            if v.get(k).is_some() {
                v[k] = value.clone();
            }
        }
        if let Some(s) = v["batch_size"].as_str() {
            if s != "auto" {
                v["batch_size"] = json!(s.parse::<u32>()?);
            }
        }
        if let Some(s) = v["threshold"].as_str() {
            v["threshold"] = json!(s.parse::<f32>()?);
        }
        let s: Self = serde_json::from_value(v)?;
        ensure!(
            s.threshold > 0. && s.threshold < 1.,
            "태그 확률 기준은 0과 1 사이여야 합니다."
        );
        ensure!(
            ["caformer_m36", "tresnet_d"].contains(&s.architecture.as_str()),
            "지원하지 않는 모델 구조입니다."
        );
        ensure!(
            ["auto", "cuda", "cpu"].contains(&s.device.as_str()),
            "분석 장치가 올바르지 않습니다."
        );
        ensure!(
            s.batch_size == "auto"
                || s.batch_size
                    .as_u64()
                    .is_some_and(|v| (1..=128).contains(&v)),
            "동시 분석 수는 1~128이어야 합니다."
        );
        ensure!(
            s.checkpoint.is_file(),
            "체크포인트 파일이 존재하지 않습니다."
        );
        atomic(&dir.join("settings.json"), &serde_json::to_vec_pretty(&s)?)?;
        Ok(s)
    }
    pub fn input_size(&self) -> u32 {
        if self.architecture == "caformer_m36" {
            448
        } else {
            640
        }
    }
    pub fn model_key(&self) -> String {
        format!(
            "{}|{}|{}|{:?}",
            self.checkpoint.display(),
            self.architecture,
            self.device,
            imaging::stamp(&self.checkpoint).ok()
        )
    }
}
fn runtime(root: &Path) -> Result<()> {
    static READY: OnceLock<()> = OnceLock::new();
    if READY.get().is_some() {
        return Ok(());
    }
    let native = if let Some(path) = env::var_os("ORT_DYLIB_PATH") {
        PathBuf::from(path)
    } else {
        #[cfg(windows)]
        {
            root.join(".runtime")
                .join("onnx-1.22.0")
                .join("onnxruntime.dll")
        }
        #[cfg(not(windows))]
        {
            let _ = root;
            PathBuf::from(if cfg!(target_os = "macos") {
                "libonnxruntime.dylib"
            } else {
                "libonnxruntime.so"
            })
        }
    };
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        ensure!(
            native.is_file(),
            "추론 런타임을 찾을 수 없습니다. teaparty.bat로 시작해 주세요."
        );
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetDllDirectoryW(path: *const u16) -> i32;
        }
        let dir: Vec<u16> = native
            .parent()
            .unwrap()
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        // The directory contains the native execution provider and its dependent DLLs.
        ensure!(
            unsafe { SetDllDirectoryW(dir.as_ptr()) } != 0,
            "추론 라이브러리 경로를 열 수 없습니다."
        );
    }
    ort::init_from(native.to_string_lossy())
        .with_name("TEA PARTY")
        .commit()?;
    let _ = READY.set(());
    Ok(())
}
pub fn input(image: &RgbImage, size: u32) -> Vec<f32> {
    let small = imageops::resize(image, size, size, FilterType::Triangle);
    let plane = (size * size) as usize;
    let mut x = vec![0.; 3 * plane];
    for (i, p) in small.pixels().enumerate() {
        for c in 0..3 {
            x[c * plane + i] = f32::from(p[c]) / 255.;
        }
    }
    x
}
pub struct Tagger {
    session: Session,
    pub gpu: bool,
    pub key: String,
    classes: Vec<String>,
    size: usize,
}
impl Tagger {
    pub fn load(settings: &Settings, root: &Path) -> Result<Self> {
        runtime(root)?;
        let model = checkpoint::model(&settings.checkpoint, &settings.architecture)?;
        let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).clamp(1, 4));
        let builder = || Session::builder()?.with_intra_threads(threads);
        let mut gpu = false;
        let session = if settings.device == "cpu" {
            builder()?.commit_from_memory(&model)?
        } else {
            let cuda = CUDAExecutionProvider::default();
            let attempt = || -> Result<Session> {
                ensure!(cuda.is_available()?, "CUDA 실행 장치를 사용할 수 없습니다.");
                Ok(builder()?
                    .with_execution_providers([cuda.build().error_on_failure()])?
                    .commit_from_memory(&model)?)
            };
            match attempt() {
                Ok(s) => {
                    gpu = true;
                    s
                }
                Err(e) if settings.device == "auto" => {
                    eprintln!("CUDA: {e}. CPU 사용");
                    builder()?.commit_from_memory(&model)?
                }
                Err(e) => return Err(e.context("CUDA 추론을 시작할 수 없습니다.")),
            }
        };
        let vocab: BTreeMap<String, String> =
            serde_json::from_str(include_str!("../image_library/inference/class.json"))?;
        let classes = (0..vocab.len())
            .map(|i| vocab[&i.to_string()].replace('_', " "))
            .collect();
        Ok(Self {
            session,
            gpu,
            key: settings.model_key(),
            classes,
            size: settings.input_size() as usize,
        })
    }
    fn scores(&mut self, inputs: &[&[f32]]) -> Result<Vec<f32>> {
        let x: Vec<f32> = inputs.iter().flat_map(|p| p.iter().copied()).collect();
        let tensor = Tensor::from_array(([inputs.len(), 3, self.size, self.size], x))?;
        let outputs = self.session.run(ort::inputs![tensor])?;
        let (shape, logits) = outputs[0].try_extract_tensor::<f32>()?;
        ensure!(
            &shape[..] == [inputs.len() as i64, self.classes.len() as i64],
            "모델 출력 크기가 올바르지 않습니다."
        );
        Ok(logits.to_vec())
    }
    pub fn tune(
        &mut self,
        input: &[f32],
        available: usize,
        cancel: impl Fn() -> bool,
        mut notify: impl FnMut(&str, String),
    ) -> usize {
        let limit = available.clamp(1, if self.gpu { 128 } else { 4 });
        if limit == 1 {
            return 1;
        }
        let free = if self.gpu { gpu_free_bytes() } else { None };
        let start = Instant::now();
        let (mut best, mut best_rate, mut count) = (1, 0., 1);
        while count <= limit && !cancel() {
            // Reserve memory for the desktop and other GPU users before trying a larger batch.
            if count > 1
                && free.is_some_and(|bytes| count as u64 * probe_bytes(self.size) > bytes * 7 / 10)
            {
                break;
            }
            notify("batch_probe", format!("배치 측정 중 · {count}장"));
            let sample = vec![input; count];
            if self.scores(&sample).is_err() {
                break;
            }
            let t = Instant::now();
            if self.scores(&sample).is_err() {
                break;
            }
            let secs = t.elapsed().as_secs_f64();
            let rate = count as f64 / secs.max(0.000001);
            notify("batch_profile", format!("{count}장 · {secs:.2}초"));
            if rate > best_rate {
                best = count;
                best_rate = rate;
            } else if rate < best_rate * 0.9 {
                break;
            }
            if secs >= 2. || start.elapsed().as_secs() >= 20 || count == limit {
                break;
            }
            count = (count * 2).min(limit);
        }
        notify("batch_selected", format!("자동 {best}장"));
        best
    }
    pub fn predict(&mut self, inputs: &[&[f32]], threshold: f32) -> Result<Vec<Vec<String>>> {
        if inputs.is_empty() {
            return Ok(vec![]);
        }
        let logits = self.scores(inputs)?;
        let cutoff = (threshold / (1. - threshold)).ln();
        Ok(logits
            .chunks_exact(self.classes.len())
            .map(|row| {
                let mut indices: Vec<_> = row
                    .iter()
                    .enumerate()
                    .filter(|(_, score)| **score >= cutoff)
                    .collect();
                indices.sort_by(|a, b| b.1.total_cmp(a.1));
                indices
                    .into_iter()
                    .map(|(i, _)| self.classes[i].clone())
                    .collect()
            })
            .collect())
    }
}
fn probe_bytes(size: usize) -> u64 {
    if size == 448 {
        220 * 1024 * 1024
    } else {
        400 * 1024 * 1024
    }
}
fn gpu_free_bytes() -> Option<u64> {
    let mut command = std::process::Command::new("nvidia-smi");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let output = command
        .args(["--query-gpu=memory.free", "--format=csv,noheader,nounits"])
        .output()
        .ok()?;
    String::from_utf8(output.stdout)
        .ok()?
        .lines()
        .next()?
        .trim()
        .parse::<u64>()
        .ok()?
        .checked_mul(1024 * 1024)
}
