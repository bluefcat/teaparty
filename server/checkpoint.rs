//! Read storage references from PyTorch ZIP checkpoints without executing pickle globals.
use anyhow::{Context, Result, bail, ensure};
use onnx_protobuf::{ModelProto, TensorProto};
use protobuf::Message;
use repugnant_pickle::{SequenceType, Value, ops::PickleOp};
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::Read,
    path::Path,
};
use zip::ZipArchive;

#[derive(Clone)]
struct Weight {
    name: String,
    kind: String,
    offset: usize,
    shape: Vec<usize>,
    stride: Vec<usize>,
}
fn entries<'v, 'p>(v: &'v Value<'p>) -> Result<Vec<(&'p str, &'v Value<'p>)>> {
    fn collect<'v, 'p>(v: &'v Value<'p>, out: &mut Vec<(&'p str, &'v Value<'p>)>) {
        if let Value::Seq(_, parts) = v {
            if let [Value::String(key), val] = parts.as_slice() {
                out.push((key, val));
            } else {
                for item in parts {
                    collect(item, out);
                }
            }
        }
    }
    let parts = match v {
        Value::Build(a, _) => return entries(a),
        Value::Seq(SequenceType::Dict, p) => p,
        Value::Global(kind, p) if matches!(kind.as_ref(),Value::Raw(op) if matches!(op.as_ref(),PickleOp::GLOBAL("collections","OrderedDict"))) => {
            p
        }
        _ => bail!("체크포인트 가중치 사전 형식이 올바르지 않습니다."),
    };
    let mut out = Vec::new();
    for item in parts {
        collect(item, &mut out);
    }
    Ok(out)
}
fn dims(v: &Value) -> Result<Vec<usize>> {
    let Value::Seq(_, xs) = v else {
        bail!("잘못된 텐서 차원")
    };
    xs.iter()
        .map(|v| match v {
            Value::Int(n) => Ok((*n).try_into()?),
            _ => bail!("잘못된 텐서 크기"),
        })
        .collect()
}
fn weights(buf: &[u8]) -> Result<HashMap<String, Weight>> {
    let (_, ops) = repugnant_pickle::parse_ops::<nom::error::VerboseError<&[u8]>>(buf)
        .map_err(|_| anyhow::anyhow!("체크포인트 메타데이터를 읽을 수 없습니다."))?;
    let (vals, _) = repugnant_pickle::evaluate(&ops, true)?;
    let mut pairs = entries(vals.first().context("빈 체크포인트")?)?;
    for wrapper in ["ema", "model", "state_dict"] {
        if let Some((_, v)) = pairs.iter().find(|(k, _)| *k == wrapper) {
            pairs = entries(v)?;
            break;
        }
    }
    let mut result = HashMap::new();
    for (key, value) in pairs {
        let Value::Global(kind, args) = value else {
            continue;
        };
        if !matches!(kind.as_ref(),Value::Raw(op) if matches!(op.as_ref(),PickleOp::GLOBAL("torch._utils","_rebuild_tensor_v2"|"_rebuild_tensor")))
        {
            continue;
        }
        let [Value::Seq(_, args)] = args.as_slice() else {
            bail!("잘못된 텐서 {key}")
        };
        let [Value::PersId(store), Value::Int(offset), shape, stride, ..] = args.as_slice() else {
            bail!("잘못된 텐서 {key}")
        };
        let Value::Seq(_, items) = store.as_ref() else {
            bail!("잘못된 저장소 {key}")
        };
        let [
            Value::String("storage"),
            Value::Raw(op),
            Value::String(id),
            ..,
        ] = items.as_slice()
        else {
            bail!("잘못된 저장소 {key}")
        };
        let PickleOp::GLOBAL("torch", kind) = op.as_ref() else {
            bail!("알 수 없는 텐서 형식 {key}")
        };
        result.insert(
            key.strip_prefix("module.").unwrap_or(key).into(),
            Weight {
                name: id.to_string(),
                kind: kind.to_string(),
                offset: (*offset).try_into()?,
                shape: dims(shape)?,
                stride: dims(stride)?,
            },
        );
    }
    Ok(result)
}
fn read_tensor(zip: &mut ZipArchive<File>, prefix: &str, w: &Weight) -> Result<Vec<u8>> {
    let bytes = match w.kind.as_str() {
        "FloatStorage" => 4,
        "HalfStorage" | "BFloat16Storage" => 2,
        "DoubleStorage" | "LongStorage" => 8,
        other => bail!("지원하지 않는 텐서 형식 {other}"),
    };
    let count = w
        .shape
        .iter()
        .try_fold(1usize, |a, &n| a.checked_mul(n))
        .context("잘못된 텐서 크기")?;
    ensure!(
        count <= 200_000_000 && w.shape.len() == w.stride.len(),
        "잘못된 텐서 크기"
    );
    let mut file = zip.by_name(&format!("{prefix}/data/{}", w.name))?;
    ensure!(
        file.size() <= 1_500_000_000,
        "잘못된 체크포인트 저장소 크기"
    );
    let mut raw = Vec::with_capacity(file.size() as usize);
    file.read_to_end(&mut raw)?;
    let mut step = 1;
    let contiguous = w.shape.iter().zip(&w.stride).rev().all(|(&n, &stride)| {
        let ok = n <= 1 || stride == step;
        step *= n;
        ok
    });
    if contiguous && w.kind == "FloatStorage" && w.offset == 0 && raw.len() == count * 4 {
        return Ok(raw);
    }
    let mut out = Vec::with_capacity(count * 4);
    for i in 0..count {
        let index = if contiguous {
            w.offset.checked_add(i)
        } else {
            let mut rem = i;
            let mut offset = Some(w.offset);
            for (&n, &s) in w.shape.iter().zip(&w.stride).rev() {
                let p = (rem % n).checked_mul(s);
                offset = offset.and_then(|a| p.and_then(|p| a.checked_add(p)));
                rem /= n;
            }
            offset
        }
        .and_then(|n| n.checked_mul(bytes))
        .context("잘못된 텐서 위치")?;
        let v = raw
            .get(index..index.checked_add(bytes).context("잘못된 텐서 범위")?)
            .context("체크포인트 데이터가 잘렸습니다.")?;
        let n = match w.kind.as_str() {
            "FloatStorage" => f32::from_le_bytes(v.try_into()?),
            "DoubleStorage" => f64::from_le_bytes(v.try_into()?) as f32,
            "HalfStorage" => half::f16::from_le_bytes(v.try_into()?).to_f32(),
            "BFloat16Storage" => half::bf16::from_le_bytes(v.try_into()?).to_f32(),
            _ => i64::from_le_bytes(v.try_into()?) as f32,
        };
        out.extend_from_slice(&n.to_le_bytes());
    }
    Ok(out)
}
pub fn model(path: &Path, arch: &str) -> Result<Vec<u8>> {
    let (template, manifest): (&[u8], &str) = match arch {
        "caformer_m36" => (
            include_bytes!("models/caformer_m36.onnx"),
            include_str!("models/caformer_m36.json"),
        ),
        "tresnet_d" => (
            include_bytes!("models/tresnet_d.onnx"),
            include_str!("models/tresnet_d.json"),
        ),
        _ => bail!("지원하지 않는 모델 구조입니다."),
    };
    let mut zip = ZipArchive::new(
        File::open(path)
            .with_context(|| format!("체크포인트를 열 수 없습니다. {}", path.display()))?,
    )?;
    let entry = zip
        .file_names()
        .find(|n| n.ends_with("/data.pkl"))
        .context("PyTorch 체크포인트가 아닙니다.")?
        .to_string();
    let prefix = entry.rsplit_once('/').unwrap().0;
    let mut buf = Vec::new();
    zip.by_name(&entry)?
        .take(32 * 1024 * 1024)
        .read_to_end(&mut buf)?;
    let mut weights = weights(&buf)?;
    let expected: BTreeMap<String, Vec<usize>> = serde_json::from_str(manifest)?;
    let prefix_attn = "head.decoder.layers.0.multihead_attn.";
    let mut merged = HashMap::new();
    for suffix in ["weight", "bias"] {
        if weights.contains_key(&format!("{prefix_attn}in_proj_container.q_proj.{suffix}")) {
            let mut bytes = Vec::new();
            for part in ["q", "k", "v"] {
                let w = weights
                    .remove(&format!(
                        "{prefix_attn}in_proj_container.{part}_proj.{suffix}"
                    ))
                    .context("누락된 어텐션 가중치")?;
                let key = format!("{prefix_attn}in_proj_{suffix}");
                let mut shape = expected.get(&key).context("모델 구조 불일치")?.clone();
                shape[0] /= 3;
                ensure!(w.shape == shape, "{key} 가중치 크기가 다릅니다.");
                bytes.extend(read_tensor(&mut zip, prefix, &w)?);
            }
            merged.insert(format!("{prefix_attn}in_proj_{suffix}"), bytes);
            let w = weights
                .remove(&format!("{prefix_attn}proj.{suffix}"))
                .context("누락된 출력 가중치")?;
            weights.insert(format!("{prefix_attn}out_proj.{suffix}"), w);
        }
    }
    for (key, shape) in &expected {
        if merged.contains_key(key) {
            continue;
        }
        if key.ends_with(".num_batches_tracked") && !weights.contains_key(key) {
            continue;
        }
        let w = weights
            .get(key)
            .with_context(|| format!("체크포인트 가중치 누락 · {key}"))?;
        ensure!(&w.shape == shape, "체크포인트 가중치 크기 불일치 · {key}");
    }
    if let Some(key) = weights.keys().find(|k| !expected.contains_key(*k)) {
        bail!("지원하지 않는 체크포인트 가중치 · {key}");
    }
    let mut model = ModelProto::parse_from_bytes(template)?;
    let graph = model.graph.as_mut().context("빈 모델")?;
    for input in graph.input.split_off(1) {
        let key = input.name;
        let shape = &expected[&key];
        let raw = match merged.remove(&key) {
            Some(v) => v,
            None => read_tensor(&mut zip, prefix, &weights[&key])?,
        };
        let mut tensor = TensorProto::new();
        tensor.name = key;
        tensor.data_type = 1;
        tensor.dims = shape.iter().map(|&n| n as i64).collect();
        tensor.raw_data = raw;
        graph.initializer.push(tensor);
    }
    Ok(model.write_to_bytes()?)
}
