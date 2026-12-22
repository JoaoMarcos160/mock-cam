//! Fundo embaçado: segmenta a pessoa com um modelo pequeno e embaça o resto.
//!
//! A inferência roda numa thread própria, sempre sobre o frame mais recente; o
//! pipeline de efeitos só compõe cada frame com a última máscara pronta.
//! Sem máscara (modelo carregando ou com erro) o quadro inteiro é embaçado:
//! o fundo nunca fica exposto.

use crate::gpublur::GpuBlur;
use anyhow::{anyhow, Result};
use gst_video::{VideoFrameExt, VideoFrameRef, VideoInfo};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};

const MODEL: &[u8] = include_bytes!("../assets/selfie_segmentation_landscape.onnx");
/// Tamanho da entrada e da saída do modelo.
const MW: usize = 256;
const MH: usize = 144;
/// Tamanho da máscara usada na composição, já refinada (ver `refine`).
const RW: usize = 640;
const RH: usize = 360;
/// Frames parados seguidos sem rodar o modelo (a 30 fps, ele ainda roda 7,5 vezes por segundo).
const MAX_SKIP: u32 = 3;
/// O blur é calculado numa grade 4x menor que a saída.
const DOWN: usize = 4;

/// Máscara RW x RH: 0 = fundo, 255 = pessoa.
type Mask = Vec<u8>;

#[derive(Default)]
struct Shared {
    enabled: AtomicBool,
    /// Força 0..1 (bits de f32).
    strength: AtomicU32,
    pending: Mutex<Option<(gst::Buffer, VideoInfo)>>,
    wake: Condvar,
    mask: Mutex<Option<Arc<Mask>>>,
    error: Mutex<Option<String>>,
    /// Compor na GPU integrada (a CPU fica de reserva).
    use_gpu: AtomicBool,
    gpu: Mutex<Gpu>,
    gpu_error: Mutex<Option<String>>,
}

#[derive(Default)]
enum Gpu {
    #[default]
    Untried,
    Ready(Box<GpuBlur>),
    Failed,
}

pub struct BgBlur {
    shared: Arc<Shared>,
    /// Sobe a thread (e carrega o modelo) só no primeiro uso.
    started: AtomicBool,
    model: &'static [u8],
}

impl Default for BgBlur {
    fn default() -> Self {
        Self::with_model(MODEL)
    }
}

impl BgBlur {
    fn with_model(model: &'static [u8]) -> Self {
        Self { shared: Arc::default(), started: AtomicBool::new(false), model }
    }

    pub fn set(&self, enabled: bool, strength: f64) {
        self.shared.strength.store((strength.clamp(0.0, 1.0) as f32).to_bits(), Ordering::Relaxed);
        let was = self.shared.enabled.swap(enabled, Ordering::SeqCst);
        if was && !enabled {
            // Máscara antiga não vale para quando religar.
            *self.shared.pending.lock().unwrap() = None;
            *self.shared.mask.lock().unwrap() = None;
        }
        if enabled && !self.started.swap(true, Ordering::SeqCst) {
            let (shared, model) = (self.shared.clone(), self.model);
            let spawned = std::thread::Builder::new().name("mockcam-seg".into()).spawn(move || worker(shared, model));
            if let Err(e) = spawned {
                *self.shared.error.lock().unwrap() = Some(format!("fundo embaçado: {e}"));
            }
        }
    }

    /// Erro do modelo, se o recurso está ligado (o quadro inteiro fica embaçado).
    pub fn error(&self) -> Option<String> {
        if !self.shared.enabled.load(Ordering::SeqCst) {
            return None;
        }
        self.shared.error.lock().unwrap().clone()
    }

    pub fn set_gpu(&self, on: bool) {
        self.shared.use_gpu.store(on, Ordering::SeqCst);
    }

    /// Falha da GPU, se isso fez a composição voltar para a CPU.
    pub fn gpu_error(&self) -> Option<String> {
        if !self.shared.enabled.load(Ordering::SeqCst) || !self.shared.use_gpu.load(Ordering::SeqCst) {
            return None;
        }
        self.shared.gpu_error.lock().unwrap().clone()
    }

    /// Compõe na GPU. `None`: use a CPU (desligada, formato sem suporte ou falha).
    fn gpu_composite(&self, buf: &gst::Buffer, info: &VideoInfo, mask: Option<&Arc<Mask>>, strength: f32) -> Option<gst::Buffer> {
        if !self.shared.use_gpu.load(Ordering::SeqCst) || !GpuBlur::supports(info) {
            return None;
        }
        let mut gpu = self.shared.gpu.lock().unwrap();
        let fail = |e: anyhow::Error| {
            tracing::warn!("fundo embaçado na GPU falhou, usando CPU: {e:#}");
            *self.shared.gpu_error.lock().unwrap() = Some(format!("fundo embaçado na CPU (GPU falhou: {e:#})"));
        };
        if matches!(*gpu, Gpu::Untried) {
            *gpu = match GpuBlur::new(RW, RH) {
                Ok(g) => {
                    tracing::info!("fundo embaçado na GPU: {}", g.renderer);
                    Gpu::Ready(Box::new(g))
                }
                Err(e) => {
                    fail(e);
                    Gpu::Failed
                }
            };
        }
        let Gpu::Ready(g) = &mut *gpu else { return None };
        match g.composite(buf, info, mask, strength) {
            Ok(out) => Some(out),
            Err(e) => {
                fail(e);
                *gpu = Gpu::Failed;
                None
            }
        }
    }

    /// Já há máscara da pessoa pronta.
    pub fn ready(&self) -> bool {
        self.shared.mask.lock().unwrap().is_some()
    }

    /// Embaça o fundo de um frame no formato de `info` (copia o buffer se for compartilhado).
    pub fn process(&self, buf: &mut gst::Buffer, info: &VideoInfo) {
        if !self.shared.enabled.load(Ordering::SeqCst) {
            return;
        }
        // O clone guarda o original, que não é alterado.
        *self.shared.pending.lock().unwrap() = Some((buf.clone(), info.clone()));
        self.shared.wake.notify_one();
        let mask = self.shared.mask.lock().unwrap().clone();
        let strength = f32::from_bits(self.shared.strength.load(Ordering::Relaxed));
        if let Some(out) = self.gpu_composite(buf, info, mask.as_ref(), strength) {
            *buf = out;
            return;
        }
        match VideoFrameRef::from_buffer_ref_writable(buf.make_mut(), info) {
            Ok(mut frame) => composite(&mut frame, mask.as_deref().map(Vec::as_slice), strength),
            Err(_) => tracing::warn!("fundo embaçado: frame fora do formato esperado"),
        }
    }
}

// ---------- inferência ----------

fn load(model: &[u8]) -> Result<ort::session::Session> {
    // 1 thread: ~5 ms por frame; mais threads quase não ajudam e gastam CPU girando.
    Ok(ort::session::Session::builder()?.with_intra_threads(1)?.commit_from_memory(model)?)
}

fn infer(s: &ort::session::Session, rgb: Vec<f32>) -> Result<Vec<f32>> {
    let name = s.inputs[0].name.clone();
    let input = ort::value::Tensor::from_array(([1usize, 3, MH, MW], rgb))?;
    let out = s.run(ort::inputs![name.as_str() => input]?)?;
    let (_, data) = out[0].try_extract_raw_tensor::<f32>()?;
    if data.len() != MW * MH {
        return Err(anyhow!("saída inesperada do modelo ({} valores)", data.len()));
    }
    Ok(data.to_vec())
}

fn worker(shared: Arc<Shared>, model: &'static [u8]) {
    let fail = |e: anyhow::Error| {
        tracing::warn!("fundo embaçado: {e:#}");
        *shared.error.lock().unwrap() = Some(format!("fundo embaçado sem recorte (quadro inteiro): {e:#}"));
        *shared.mask.lock().unwrap() = None;
    };
    let session = match load(model) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let mut smooth: Vec<f32> = Vec::new();
    // Entrada da última inferência, e quantos frames parados foram pulados desde então.
    let (mut seen, mut skipped) = (Vec::new(), 0);
    loop {
        let (buf, info) = {
            let mut g = shared.pending.lock().unwrap();
            loop {
                if let Some(job) = g.take() {
                    break job;
                }
                g = shared.wake.wait(g).unwrap();
            }
        };
        let Ok(frame) = VideoFrameRef::from_buffer_ref_readable(&buf, &info) else { continue };
        let input = model_input(&frame);
        let fresh = shared.mask.lock().unwrap().is_none();
        // Cena parada: a máscara continua valendo, e a CPU do modelo é poupada.
        if !fresh && skipped < MAX_SKIP && !moved(&seen, &input) {
            skipped += 1;
            continue;
        }
        let small = luma_of(&input);
        (seen, skipped) = (input.clone(), 0);
        let t0 = std::time::Instant::now();
        let out = match infer(&session, input) {
            Ok(o) => o,
            Err(e) => return fail(e),
        };
        tracing::debug!("segmentação: {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0);
        // Média com o frame anterior: a borda treme menos.
        if smooth.len() != out.len() || shared.mask.lock().unwrap().is_none() {
            smooth = out;
        } else {
            for (s, n) in smooth.iter_mut().zip(out) {
                *s += (n - *s) * 0.65;
            }
        }
        let t0 = std::time::Instant::now();
        let mask = refine(&smooth, &small, &luma(&frame));
        tracing::debug!("refino da máscara: {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0);
        if shared.enabled.load(Ordering::SeqCst) {
            *shared.mask.lock().unwrap() = Some(Arc::new(mask));
        }
    }
}

/// Algum bloco 16x16 da entrada do modelo mudou além do ruído de câmera (~5 níveis de 255)?
/// Por blocos, para um movimento pequeno (uma mão) não se diluir na média do quadro.
fn moved(before: &[f32], now: &[f32]) -> bool {
    const B: usize = 16;
    if before.len() != now.len() {
        return true;
    }
    (0..MH / B).any(|by| {
        (0..MW / B).any(|bx| {
            let mut sum = 0.0;
            for c in 0..3 {
                for y in by * B..(by + 1) * B {
                    let at = c * MW * MH + y * MW + bx * B;
                    sum += before[at..at + B].iter().zip(&now[at..at + B]).map(|(a, b)| (a - b).abs()).sum::<f32>();
                }
            }
            sum / (3 * B * B) as f32 > 0.02
        })
    })
}

/// Probabilidade → alfa, com transição suave entre 0.2 e 0.8.
fn edge(p: f32) -> u8 {
    let t = ((p - 0.2) / 0.6).clamp(0.0, 1.0);
    (t * t * (3.0 - 2.0 * t) * 255.0 + 0.5) as u8
}

/// Luminância 0..1 da entrada do modelo.
fn luma_of(rgb: &[f32]) -> Vec<f32> {
    let n = MW * MH;
    (0..n).map(|i| 0.299 * rgb[i] + 0.587 * rgb[n + i] + 0.114 * rgb[2 * n + i]).collect()
}

/// Luminância 0..1 do frame, reduzida para RW x RH.
fn luma(frame: &VideoFrameRef<&gst::BufferRef>) -> Vec<f32> {
    let f = frame.info().format_info();
    let data = &frame.plane_data(f.plane()[0]).unwrap()[f.poffset()[0] as usize..];
    let (stride, step) = (frame.info().comp_stride(0) as usize, f.pixel_stride()[0] as usize);
    let (w, h) = (frame.info().width() as usize, frame.info().height() as usize);
    // Média de 4 amostras dentro da célula.
    let at = |i: usize, d: usize, src: usize, dst: usize| (i * 4 + d) * src / (dst * 4);
    let cols: Vec<_> = (0..RW).map(|x| (at(x, 1, w, RW) * step, at(x, 3, w, RW) * step)).collect();
    let mut out = Vec::with_capacity(RW * RH);
    for y in 0..RH {
        let (r0, r1) = (&data[at(y, 1, h, RH) * stride..], &data[at(y, 3, h, RH) * stride..]);
        out.extend(cols.iter().map(|&(a, b)| {
            let sum = r0[a] as u32 + r0[b] as u32 + r1[a] as u32 + r1[b] as u32;
            ((sum as f32 / 4.0 - 16.0) / 219.0).clamp(0.0, 1.0)
        }));
    }
    out
}

/// Amplia a saída do modelo para RW x RH sem degraus: filtro guiado pela imagem
/// (perto da borda, a probabilidade vira uma função linear da luminância e segue o
/// contorno real). A curva de alfa vem só depois de ampliar: aplicada na resolução
/// do modelo, cada célula viraria um degrau visível.
fn refine(p: &[f32], small: &[f32], full: &[f32]) -> Mask {
    /// Raio da janela, em células do modelo.
    const R: usize = 2;
    /// Variância de luminância abaixo da qual a imagem é tratada como lisa (ruído).
    const EPS: f32 = 0.01;
    let mean = |mut v: Vec<f32>| {
        box_blur(&mut v, MW, MH, R);
        v
    };
    let mul = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| x * y).collect::<Vec<f32>>();
    let (mi, mp) = (mean(small.to_vec()), mean(p.to_vec()));
    let (ii, ip) = (mean(mul(small, small)), mean(mul(small, p)));
    let (mut a, mut b) = (vec![0f32; MW * MH], vec![0f32; MW * MH]);
    for i in 0..MW * MH {
        a[i] = (ip[i] - mi[i] * mp[i]) / ((ii[i] - mi[i] * mi[i]).max(0.0) + EPS);
        b[i] = mp[i] - a[i] * mi[i];
    }
    let (a, b) = (mean(a), mean(b));

    let (xs, ys) = (lerp_table(RW, MW), lerp_table(RH, MH));
    let mut out = Vec::with_capacity(RW * RH);
    let (mut la, mut lb) = (vec![0f32; MW], vec![0f32; MW]);
    for (&(y0, y1, t), guide) in ys.iter().zip(full.chunks_exact(RW)) {
        let t = t as f32 / 256.0;
        for x in 0..MW {
            la[x] = a[y0 * MW + x] + (a[y1 * MW + x] - a[y0 * MW + x]) * t;
            lb[x] = b[y0 * MW + x] + (b[y1 * MW + x] - b[y0 * MW + x]) * t;
        }
        out.extend(xs.iter().zip(guide).map(|(&(x0, x1, t), &g)| {
            let t = t as f32 / 256.0;
            edge((la[x0] + (la[x1] - la[x0]) * t) * g + lb[x0] + (lb[x1] - lb[x0]) * t)
        }));
    }
    out
}

/// Reduz o frame para RGB 0..1 planar no tamanho do modelo.
fn model_input(frame: &VideoFrameRef<&gst::BufferRef>) -> Vec<f32> {
    let mut rgb = vec![0f32; 3 * MW * MH];
    let comp: Vec<_> = (0..3u32)
        .map(|c| {
            let data = frame.plane_data(frame.info().format_info().plane()[c as usize]).unwrap();
            let c = c as usize;
            (
                &data[frame.info().format_info().poffset()[c] as usize..],
                frame.info().comp_stride(c as u8) as usize,
                frame.info().format_info().pixel_stride()[c] as usize,
                frame.info().comp_width(c as u8) as usize,
                frame.info().comp_height(c as u8) as usize,
            )
        })
        .collect();
    for y in 0..MH {
        for x in 0..MW {
            let mut yuv = [0f32; 3];
            for (v, &(data, stride, step, w, h)) in yuv.iter_mut().zip(&comp) {
                // Média de 4 amostras dentro da célula.
                let mut sum = 0u32;
                for (dx, dy) in [(1, 1), (3, 1), (1, 3), (3, 3)] {
                    let sx = (x * 4 + dx) * w / (MW * 4);
                    let sy = (y * 4 + dy) * h / (MH * 4);
                    sum += data[sy * stride + sx * step] as u32;
                }
                *v = sum as f32 / 4.0;
            }
            let l = (yuv[0] - 16.0) * 1.164;
            let (u, v) = (yuv[1] - 128.0, yuv[2] - 128.0);
            let px = [l + 1.596 * v, l - 0.392 * u - 0.813 * v, l + 2.017 * u];
            for (c, p) in px.into_iter().enumerate() {
                rgb[c * MW * MH + y * MW + x] = (p / 255.0).clamp(0.0, 1.0);
            }
        }
    }
    rgb
}

// ---------- composição ----------

/// Para cada posição de destino: índices vizinhos na origem e peso (0..256) do segundo.
fn lerp_table(dst: usize, src: usize) -> Vec<(usize, usize, u32)> {
    (0..dst)
        .map(|i| {
            let p = ((i as f32 + 0.5) * src as f32 / dst as f32 - 0.5).clamp(0.0, (src - 1) as f32);
            let a = p as usize;
            (a, (a + 1).min(src - 1), ((p - a as f32) * 256.0) as u32)
        })
        .collect()
}

#[inline]
fn bilinear(grid: &[u8], w: usize, x: (usize, usize, u32), y: (usize, usize, u32)) -> u32 {
    let row = |r: usize| grid[r * w + x.0] as u32 * (256 - x.2) + grid[r * w + x.1] as u32 * x.2;
    (row(y.0) * (256 - y.2) + row(y.1) * y.2) >> 16
}

/// Box blur separável com bordas repetidas.
fn box_blur(v: &mut [f32], w: usize, h: usize, r: usize) {
    let mut line = vec![0f32; w.max(h)];
    let mut pass = |v: &mut [f32], start: usize, step: usize, n: usize| {
        for (i, l) in line[..n].iter_mut().enumerate() {
            *l = v[start + i * step];
        }
        let at = |i: isize| line[i.clamp(0, n as isize - 1) as usize];
        let r = r as isize;
        let mut sum: f32 = (-r..=r).map(at).sum();
        for i in 0..n {
            v[start + i * step] = sum / (2 * r + 1) as f32;
            sum += at(i as isize + r + 1) - at(i as isize - r);
        }
    };
    for y in 0..h {
        pass(v, y * w, 1, w);
    }
    for x in 0..w {
        pass(v, x, w, h);
    }
}

fn composite(frame: &mut VideoFrameRef<&mut gst::BufferRef>, mask: Option<&[u8]>, strength: f32) {
    let info = frame.info().clone();
    let (fw, fh) = (info.width() as usize, info.height() as usize);
    let (gw, gh) = ((fw / DOWN).max(1), (fh / DOWN).max(1));
    let radius = 1 + (strength * 7.0).round() as usize;

    // Peso de cada célula no blur: só o fundo entra, para a pessoa não criar halo.
    let weight: Vec<f32> = match mask {
        Some(m) => {
            let (xs, ys) = (lerp_table(gw, RW), lerp_table(gh, RH));
            ys.iter()
                .flat_map(|&y| xs.iter().map(move |&x| 1.001 - bilinear(m, RW, x, y) as f32 / 255.0))
                .collect()
        }
        None => vec![1.0; gw * gh],
    };
    let mut norm = weight.clone();
    for _ in 0..2 {
        box_blur(&mut norm, gw, gh, radius);
    }

    for c in 0..3usize {
        let f = info.format_info();
        let (plane, offset) = (f.plane()[c], f.poffset()[c] as usize);
        let step = f.pixel_stride()[c] as usize;
        let stride = info.comp_stride(c as u8) as usize;
        let (w, h) = (info.comp_width(c as u8) as usize, info.comp_height(c as u8) as usize);
        let Ok(data) = frame.plane_data_mut(plane) else { return };
        let data = &mut data[offset..];

        // Reduz o componente para a grade (média por célula).
        let cols: Vec<(usize, usize)> = (0..gw).map(|g| (g * w / gw, ((g + 1) * w / gw).max(g * w / gw + 1))).collect();
        let mut grid = vec![0f32; gw * gh];
        let mut sums = vec![0u32; gw];
        for (gy, cells) in grid.chunks_exact_mut(gw).enumerate() {
            let (y0, y1) = (gy * h / gh, ((gy + 1) * h / gh).max(gy * h / gh + 1));
            sums.fill(0);
            for y in y0..y1 {
                let row = &data[y * stride..][..(w - 1) * step + 1];
                for (sum, &(x0, x1)) in sums.iter_mut().zip(&cols) {
                    *sum += row[x0 * step..=(x1 - 1) * step].iter().step_by(step).map(|&p| p as u32).sum::<u32>();
                }
            }
            for (((cell, &sum), &(x0, x1)), &wt) in cells.iter_mut().zip(&sums).zip(&cols).zip(&weight[gy * gw..]) {
                *cell = sum as f32 / ((x1 - x0) * (y1 - y0)) as f32 * wt;
            }
        }
        for _ in 0..2 {
            box_blur(&mut grid, gw, gh, radius);
        }
        let blurred: Vec<u8> = grid.iter().zip(&norm).map(|(v, n)| (v / n).round().clamp(0.0, 255.0) as u8).collect();

        // Amplia e mistura. A interpolação vertical é feita uma vez por linha.
        let (bx, by) = (lerp_table(w, gw), lerp_table(h, gh));
        let (mx, my) = (lerp_table(w, RW), lerp_table(h, RH));
        let blend = |first: usize, rows: &mut [u8]| {
            let mut bg_line = vec![0u32; gw];
            let mut person_line = vec![0u32; RW];
            for (y, row) in (first..h).zip(rows.chunks_mut(stride)) {
                lerp_row(&mut bg_line, &blurred, by[y]);
                if let Some(m) = mask {
                    lerp_row(&mut person_line, m, my[y]);
                }
                let row = &mut row[..(w - 1) * step + 1];
                for ((px, &x), &m) in row.iter_mut().step_by(step).zip(&bx).zip(&mx) {
                    let person = lerp(&person_line, m);
                    if person < 255 {
                        *px = ((*px as u32 * person + lerp(&bg_line, x) * (255 - person) + 127) / 255) as u8;
                    }
                }
            }
        };
        // Metade das linhas em outra thread: sem isso 1080p30 não cabe no tempo de um frame.
        let half = h.div_ceil(2);
        let (top, bottom) = data.split_at_mut((half * stride).min(data.len()));
        std::thread::scope(|sc| {
            sc.spawn(|| blend(half, bottom));
            blend(0, top);
        });
    }
}

/// Interpola duas linhas da grade (resultado em ponto fixo, x256).
fn lerp_row(out: &mut [u32], grid: &[u8], (a, b, t): (usize, usize, u32)) {
    let w = out.len();
    for ((o, &p), &q) in out.iter_mut().zip(&grid[a * w..][..w]).zip(&grid[b * w..][..w]) {
        *o = p as u32 * (256 - t) + q as u32 * t;
    }
}

#[inline]
fn lerp(line: &[u32], (a, b, t): (usize, usize, u32)) -> u32 {
    (line[a] * (256 - t) + line[b] * t) >> 16
}

#[cfg(test)]
mod tests {
    use super::*;
    use gst_video::VideoFormat;

    const FORMATS: [VideoFormat; 3] = [VideoFormat::Yuy2, VideoFormat::I420, VideoFormat::Nv12];

    /// Frame com ruído determinístico (detalhe que o blur precisa destruir).
    fn noise(format: VideoFormat) -> (VideoInfo, Vec<u8>) {
        gst::init().unwrap();
        let info = VideoInfo::builder(format, 320, 180).build().unwrap();
        let mut seed = 1u32;
        let data = (0..info.size())
            .map(|_| {
                seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
                (seed >> 16) as u8
            })
            .collect();
        (info, data)
    }

    fn run(info: &VideoInfo, data: &[u8], mask: Option<&[u8]>) -> Vec<u8> {
        let mut buf = gst::Buffer::from_slice(data.to_vec()).copy_deep().unwrap();
        {
            let mut frame = VideoFrameRef::from_buffer_ref_writable(buf.make_mut(), info).unwrap();
            composite(&mut frame, mask, 0.6);
        }
        let out = buf.map_readable().unwrap().to_vec();
        out
    }

    fn roughness(d: &[u8]) -> u64 {
        // Vizinhos a 4 bytes: mesmo componente nos três formatos.
        d.windows(5).map(|w| w[0].abs_diff(w[4]) as u64).sum()
    }

    #[test]
    fn person_is_untouched_and_background_is_blurred() {
        for f in FORMATS {
            let (info, data) = noise(f);
            assert_eq!(run(&info, &data, Some(&vec![255; RW * RH])), data, "{f:?}");
            for mask in [Some(vec![0; RW * RH]), None] {
                let out = run(&info, &data, mask.as_deref());
                assert!(roughness(&out) < roughness(&data) / 5, "{f:?}");
            }
        }
    }

    #[test]
    fn shared_buffer_is_not_modified_and_broken_model_blurs_everything() {
        let (info, data) = noise(VideoFormat::I420);
        let blur = BgBlur::with_model(b"nao e um modelo");
        blur.set(true, 0.6);
        for _ in 0..200 {
            if blur.error().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(blur.error().is_some());
        let original = gst::Buffer::from_slice(data.clone());
        let mut out = original.clone();
        blur.process(&mut out, &info);
        assert_eq!(original.map_readable().unwrap().as_slice(), &data[..]);
        assert!(roughness(&out.map_readable().unwrap()) < roughness(&data) / 5);
        blur.set(false, 0.6);
        assert!(blur.error().is_none());
    }

    /// Só roda onde há GPU integrada com EGL.
    #[test]
    fn gpu_matches_cpu() {
        let (info, data) = noise(VideoFormat::Yuy2);
        let mut gpu = match GpuBlur::new(RW, RH) {
            Ok(g) => g,
            Err(e) => return eprintln!("sem GPU integrada, teste pulado: {e:#}"),
        };
        let input = gst::Buffer::from_slice(data.clone());
        let mut on_gpu = |mask: Option<Vec<u8>>| {
            let out = gpu.composite(&input, &info, mask.map(Arc::new).as_ref(), 0.6).unwrap();
            let v = out.map_readable().unwrap().to_vec();
            v
        };
        assert_eq!(on_gpu(Some(vec![255; RW * RH])), data, "pessoa tem de sair intacta");
        // Metade esquerda pessoa, metade direita fundo: pega eixo trocado ou invertido.
        let half: Vec<u8> = (0..RW * RH).map(|i| if i % RW < RW / 2 && i / RW < RH / 2 { 255 } else { 0 }).collect();
        for mask in [None, Some(vec![0; RW * RH]), Some(half)] {
            let cpu = run(&info, &data, mask.as_deref());
            let out = on_gpu(mask);
            let diff: u64 = out.iter().zip(&cpu).map(|(a, b)| a.abs_diff(*b) as u64).sum();
            let mean = diff as f64 / cpu.len() as f64;
            assert!(mean < 3.0, "diferença média {mean}");
        }
    }

    #[test]
    fn small_motion_is_detected_but_noise_is_not() {
        let still = vec![0.5f32; 3 * MW * MH];
        let noisy: Vec<f32> = (0..still.len()).map(|i| 0.5 + if i % 2 == 0 { 0.01 } else { -0.01 }).collect();
        assert!(!moved(&still, &noisy));
        let mut hand = still.clone();
        for c in 0..3 {
            for y in 64..76 {
                hand[c * MW * MH + y * MW + 100..][..12].fill(0.9);
            }
        }
        assert!(moved(&still, &hand));
        assert!(moved(&[], &still));
    }

    /// Borda inclinada dura no modelo: na máscara ampliada, o alfa só pode depender da
    /// distância até a reta. Degraus aparecem como variação ao longo da borda.
    #[test]
    fn refined_edge_has_no_steps() {
        let line = |x: f32, y: f32| x - 0.5 - (y - 0.5) * 0.3;
        let p: Vec<f32> = (0..MW * MH)
            .map(|i| {
                let (x, y) = ((i % MW) as f32 + 0.5, (i / MW) as f32 + 0.5);
                if line(x / MW as f32, y / MH as f32) > 0.0 { 1.0 } else { 0.0 }
            })
            .collect();
        let mask = refine(&p, &vec![0.5; MW * MH], &vec![0.5; RW * RH]);
        // Posição onde cada linha cruza 50%, comparada com a reta ideal.
        let mut worst = 0f32;
        for y in 20..RH - 20 {
            let row = &mask[y * RW..][..RW];
            let x = row.iter().position(|&v| v >= 128).unwrap();
            let (l, r) = (row[x - 1] as f32, row[x] as f32);
            let cross = x as f32 - 0.5 + (127.5 - l) / (r - l);
            let ideal = (0.5 + ((y as f32 + 0.5) / RH as f32 - 0.5) * 0.3) * RW as f32;
            worst = worst.max((cross - ideal).abs());
        }
        // Uma célula do modelo tem 2,5 pixels da máscara.
        assert!(worst < 0.6, "desvio de {worst} px");
    }

    #[test]
    fn embedded_model_runs() {
        let s = load(MODEL).unwrap();
        assert_eq!(infer(&s, vec![0.5; 3 * MW * MH]).unwrap().len(), MW * MH);
    }
}
