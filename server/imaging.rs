use anyhow::{Context, Result, ensure};
use image::{
    DynamicImage, ImageDecoder, ImageReader, Rgb, RgbImage,
    codecs::jpeg::JpegEncoder,
    imageops::{self, FilterType},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::{BufRead, Cursor, Seek},
    path::Path,
    time::UNIX_EPOCH,
};

pub const EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "bmp", "gif", "tif", "tiff"];
pub fn supported(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

pub fn stamp(path: &Path) -> Result<(i64, i64)> {
    let m = path.metadata()?;
    Ok((
        m.modified()?
            .duration_since(UNIX_EPOCH)?
            .as_nanos()
            .try_into()?,
        m.len().try_into()?,
    ))
}
fn decode<R: BufRead + Seek>(reader: ImageReader<R>) -> Result<RgbImage> {
    let mut decoder = reader.with_guessed_format()?.into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    if !image.color().has_alpha() {
        return Ok(image.into_rgb8());
    }
    let rgba = image.into_rgba8();
    Ok(RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        let blend = |c| (255 - ((255 - u32::from(c)) * u32::from(a) + 127) / 255) as u8;
        Rgb([blend(r), blend(g), blend(b)])
    }))
}
pub fn read_rgb(path: &Path) -> Result<RgbImage> {
    decode(ImageReader::open(path)?).with_context(|| format!("{}", path.display()))
}
pub fn validate_bytes(bytes: &[u8]) -> Result<()> {
    decode(ImageReader::new(Cursor::new(bytes))).map(|_| ())
}

unsafe extern "C" {
    fn teaparty_pdq(
        rgb: *const u8,
        width: i32,
        height: i32,
        a: *mut f32,
        b: *mut f32,
        hash: *mut u8,
    ) -> i32;
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fingerprint {
    pub bytes: [u8; 32],
    pub quality: i32,
}
impl Fingerprint {
    pub fn distance(&self, other: &Self) -> u32 {
        self.bytes
            .iter()
            .zip(other.bytes)
            .map(|(a, b)| (a ^ b).count_ones())
            .sum()
    }
    pub fn matches(&self, other: &Self) -> bool {
        self.quality >= 50 && other.quality >= 50 && self.distance(other) <= 31
    }
}
pub fn pdq(image: &RgbImage) -> Result<Fingerprint> {
    let (w, h) = image.dimensions();
    let n = usize::try_from(u64::from(w) * u64::from(h))?;
    ensure!(
        n > 0 && n <= (i32::MAX as usize) / 3,
        "PDQ 이미지 크기가 올바르지 않습니다."
    );
    let mut a = vec![0.; n];
    let mut b = vec![0.; n];
    let mut bytes = [0; 32];
    // The reference implementation reads w*h RGB triplets and writes w*h floats into each buffer.
    let quality = unsafe {
        teaparty_pdq(
            image.as_raw().as_ptr(),
            w as i32,
            h as i32,
            a.as_mut_ptr(),
            b.as_mut_ptr(),
            bytes.as_mut_ptr(),
        )
    };
    Ok(Fingerprint { bytes, quality })
}
pub fn jpeg(image: &RgbImage, width: u32, height: u32, quality: u8) -> Result<Vec<u8>> {
    let scale = (width as f64 / image.width() as f64)
        .min(height as f64 / image.height() as f64)
        .min(1.);
    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut bytes, quality);
    if scale < 1.0 {
        let resized = imageops::resize(
            image,
            (scale * image.width() as f64).round().max(1.) as u32,
            (scale * image.height() as f64).round().max(1.) as u32,
            FilterType::Lanczos3,
        );
        encoder.encode_image(&resized)?;
    } else {
        encoder.encode_image(image)?;
    }
    Ok(bytes)
}
#[derive(Serialize, Deserialize, Clone)]
pub struct Color {
    pub rgb: [u8; 3],
    pub weight: f32,
}
fn palette(mut pixels: Vec<[u8; 3]>) -> Vec<Color> {
    let count = pixels.len();
    let mut groups = vec![pixels.as_mut_slice()];
    while groups.len() < 6 {
        let best = groups
            .iter()
            .enumerate()
            .filter_map(|(i, group)| {
                let mut low = [255; 3];
                let mut high = [0; 3];
                for rgb in group.iter() {
                    for c in 0..3 {
                        low[c] = low[c].min(rgb[c]);
                        high[c] = high[c].max(rgb[c]);
                    }
                }
                let (axis, span) = (0..3)
                    .map(|c| (c, high[c] - low[c]))
                    .max_by_key(|&(_, n)| n)?;
                (span > 0).then_some((usize::from(span) * group.len(), i, axis))
            })
            .max();
        let Some((_, index, axis)) = best else { break };
        let group = groups.swap_remove(index);
        group.sort_unstable_by_key(|rgb| rgb[axis]);
        let mid = group.len() / 2;
        let split = group.partition_point(|p| p[axis] < group[mid][axis]);
        let split = if split == 0 {
            group.partition_point(|p| p[axis] == group[mid][axis])
        } else {
            split
        };
        let (a, b) = group.split_at_mut(split);
        groups.push(a);
        groups.push(b);
    }
    let mut colors: Vec<_> = groups
        .into_iter()
        .map(|g| {
            let rgb = std::array::from_fn(|c| {
                ((g.iter().map(|p| usize::from(p[c])).sum::<usize>() + g.len() / 2) / g.len()) as u8
            });
            Color {
                rgb,
                weight: (g.len() as f32 / count as f32 * 10000.).round() / 10000.,
            }
        })
        .collect();
    colors.sort_by(|a, b| b.weight.total_cmp(&a.weight));
    colors
}
pub fn colors(image: &RgbImage) -> (Vec<Color>, Value) {
    let sample = imageops::resize(image, 128, 128, FilterType::Nearest);
    let cells: Vec<Vec<Vec<Color>>> = (0..8)
        .map(|y| {
            (0..8)
                .map(|x| {
                    let block = imageops::crop_imm(&sample, x * 16, y * 16, 16, 16).to_image();
                    palette(block.pixels().map(|p| p.0).collect())
                })
                .collect()
        })
        .collect();
    (
        palette(sample.pixels().map(|p| p.0).collect()),
        json!({"version":2,"cells":cells}),
    )
}
pub fn lab(rgb: [u8; 3]) -> [f32; 3] {
    let [r, g, b] = rgb.map(|c| {
        let n = f64::from(c) / 255.;
        if n > 0.04045 {
            ((n + 0.055) / 1.055).powf(2.4)
        } else {
            n / 12.92
        }
    });
    let f = |x: f64| {
        if x > 0.008856 {
            x.cbrt()
        } else {
            7.787 * x + 16. / 116.
        }
    };
    let x = f((0.4124564 * r + 0.3575761 * g + 0.1804375 * b) / 0.95047);
    let y = f(0.2126729 * r + 0.7151522 * g + 0.0721750 * b);
    let z = f((0.0193339 * r + 0.1191920 * g + 0.9503041 * b) / 1.08883);
    [
        (116. * y - 16.) as f32,
        (500. * (x - y)) as f32,
        (200. * (y - z)) as f32,
    ]
}
pub fn pack_grid(grid: &Value) -> Vec<u8> {
    let mut buf = vec![f32::INFINITY; 64 * 6 * 3];
    let modern = grid.get("cells").is_some();
    let cells = grid.get("cells").unwrap_or(grid);
    for i in 0..64 {
        let cell = &cells[i / 8][i % 8];
        let rgbs: Vec<_> = if modern {
            cell.as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["weight"].as_f64().unwrap_or(0.) >= 0.03)
                .map(|v| &v["rgb"])
                .take(6)
                .collect()
        } else {
            vec![cell]
        };
        for (slot, rgb) in rgbs.into_iter().enumerate() {
            if let Ok(rgb) = serde_json::from_value::<[u8; 3]>(rgb.clone()) {
                let n = (i * 6 + slot) * 3;
                buf[n..n + 3].copy_from_slice(&lab(rgb));
            }
        }
    }
    buf.into_iter().flat_map(f32::to_le_bytes).collect()
}
pub fn distance(blob: &[u8], points: &[(usize, [f32; 3])]) -> f32 {
    if blob.len() != 64 * 6 * 3 * 4 {
        return f32::INFINITY;
    }
    points
        .iter()
        .map(|(idx, lab)| {
            blob[idx * 72..(idx + 1) * 72]
                .chunks_exact(12)
                .map(|pixel| {
                    lab.iter()
                        .zip(pixel.chunks_exact(4))
                        .map(|(c, bytes)| {
                            (c - f32::from_le_bytes(bytes.try_into().unwrap())).powi(2)
                        })
                        .sum::<f32>()
                })
                .fold(f32::INFINITY, f32::min)
        })
        .fold(0., f32::max)
        .sqrt()
}
