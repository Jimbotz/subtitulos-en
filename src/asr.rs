//! Hilo de transcripción: segmenta el audio por silencios y lo pasa a Whisper (CPU).

use crate::audio::TARGET_RATE;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperVadContext,
    WhisperVadContextParams,
};

pub struct Model {
    pub id: &'static str,
    pub label: &'static str,
    pub file: &'static str,
    pub size_mb: u32,
}

pub const MODELS: &[Model] = &[
    Model { id: "tiny", label: "Tiny (muy ligero, menos preciso)", file: "ggml-tiny.en-q5_1.bin", size_mb: 31 },
    Model { id: "base", label: "Base (ligero, buena precisión)", file: "ggml-base.en-q5_1.bin", size_mb: 57 },
    Model { id: "small", label: "Small (recomendado, muy preciso)", file: "ggml-small.en-q5_1.bin", size_mb: 181 },
];

pub fn model_by_id(id: &str) -> &'static Model {
    MODELS.iter().find(|m| m.id == id).unwrap_or(&MODELS[2])
}

pub enum Event {
    Status(String),
    Partial(String),
    Final(String),
    /// (id de la línea, traducción al español)
    Translated(u64, String),
    /// estado del traductor (descargando/cargando); None cuando ya está listo
    TrStatus(Option<String>),
}

pub enum Cmd {
    LoadModel(&'static Model),
}

/// Ajustes compartidos con la interfaz (lectura sin bloqueos).
pub struct Shared {
    pub paused: AtomicBool,
    pub live_preview: AtomicBool,
    /// umbral RMS de voz * 10000
    pub threshold: AtomicU32,
    pub threads: AtomicU32,
}

const FRAME: usize = (TARGET_RATE as usize) * 30 / 1000; // 30 ms
const SR: usize = TARGET_RATE as usize;
const MAX_SEG: usize = SR * 10; // corte forzado a los 10 s
const MIN_CUT: usize = SR * 6; // buscar el punto más silencioso entre 6 y 10 s
const END_SILENCE_FRAMES: usize = 20; // 600 ms de silencio cierran la frase
const PARTIAL_EVERY: usize = SR * 3 / 2; // vista previa cada 1.5 s de audio nuevo (o más si el CPU no da)
const VAD_FILE: &str = "ggml-silero-v5.1.2.bin";
const VAD_URL: &str = "https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v5.1.2.bin";

pub fn spawn(
    models_dir: PathBuf,
    initial: &'static Model,
    audio_rx: Receiver<Vec<f32>>,
    cmd_rx: Receiver<Cmd>,
    ev: Sender<Event>,
    shared: Arc<Shared>,
    wake: impl Fn() + Send + 'static,
) {
    std::thread::Builder::new()
        .name("asr".into())
        .spawn(move || {
            let send = |e: Event| {
                let _ = ev.send(e);
                wake();
            };
            let mut state = None;
            let mut pending = Some(initial);
            let mut buf: Vec<f32> = Vec::with_capacity(MAX_SEG * 2);
            let mut last_partial_len = 0usize;
            let mut last_final = String::new();
            // segundos que tardó la última vista previa: espaciar las siguientes si el CPU va justo
            let mut preview_cost = 0f32;
            // Silero VAD (~1 MB): no correr Whisper sobre música o ruido. Si falla, se sigue sin él.
            let mut vad = load_vad(&models_dir, &send);

            loop {
                if let Ok(Cmd::LoadModel(m)) = cmd_rx.try_recv() {
                    pending = Some(m);
                }
                if let Some(m) = pending.take() {
                    state = None;
                    let what = format!("modelo {} ({} MB, solo la primera vez)", m.id, m.size_mb);
                    match ensure_file(&models_dir, m.file, &model_url(m.file), &what, &send) {
                        Ok(path) => {
                            send(Event::Status(format!("Cargando modelo {}…", m.id)));
                            let mut p = WhisperContextParameters::default();
                            p.use_gpu(false);
                            match WhisperContext::new_with_params(&path, p) {
                                Ok(c) => {
                                    state = c.create_state().ok();
                                    send(Event::Status(format!("Escuchando · {}", m.id)));
                                }
                                Err(e) => send(Event::Status(format!("Error al cargar modelo: {e}"))),
                            }
                        }
                        Err(e) => send(Event::Status(e)),
                    }
                    // descartar lo acumulado mientras cargaba
                    while audio_rx.try_recv().is_ok() {}
                    buf.clear();
                }

                match audio_rx.recv_timeout(Duration::from_millis(150)) {
                    Ok(chunk) => {
                        if !shared.paused.load(Ordering::Relaxed) {
                            buf.extend_from_slice(&chunk);
                        }
                        while let Ok(c) = audio_rx.try_recv() {
                            if !shared.paused.load(Ordering::Relaxed) {
                                buf.extend_from_slice(&c);
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                let Some(st) = state.as_mut() else { continue };
                if shared.paused.load(Ordering::Relaxed) {
                    if !buf.is_empty() {
                        buf.clear();
                        last_partial_len = 0;
                        send(Event::Partial(String::new()));
                    }
                    continue;
                }

                let thr = shared.threshold.load(Ordering::Relaxed) as f32 / 10000.0;
                let threads = shared.threads.load(Ordering::Relaxed) as i32;
                let energies: Vec<f32> = buf.chunks(FRAME).map(rms).collect();
                let speech = energies.iter().filter(|&&e| e > thr).count();
                let trailing_silence = energies.iter().rev().take_while(|&&e| e <= thr).count();

                if speech < 4 {
                    // solo silencio/ruido: conservar los últimos 300 ms
                    if buf.len() > SR {
                        let keep = SR * 3 / 10;
                        buf.drain(..buf.len() - keep);
                        last_partial_len = 0;
                    }
                    continue;
                }

                let mut finalize_at = None;
                if trailing_silence >= END_SILENCE_FRAMES && buf.len() >= SR {
                    finalize_at = Some(buf.len());
                } else if buf.len() >= MAX_SEG {
                    // cortar en el punto más silencioso entre 6 y 10 s
                    let from = MIN_CUT / FRAME;
                    let to = (MAX_SEG / FRAME).min(energies.len());
                    let (best, _) = energies[from..to]
                        .iter()
                        .enumerate()
                        .fold((0, f32::MAX), |acc, (i, &e)| if e < acc.1 { (i, e) } else { acc });
                    finalize_at = Some((from + best + 1) * FRAME);
                }

                if let Some(cut) = finalize_at {
                    let cut = cut.min(buf.len());
                    let seg = &buf[..cut];
                    let text = if has_speech(vad.as_mut(), seg) { transcribe(st, seg, threads) } else { None };
                    buf.drain(..cut);
                    last_partial_len = 0;
                    send(Event::Partial(String::new()));
                    if let Some(t) = text {
                        if t != last_final {
                            last_final = t.clone();
                            send(Event::Final(t));
                        }
                    }
                } else if shared.live_preview.load(Ordering::Relaxed)
                    && buf.len() >= last_partial_len + PARTIAL_EVERY.max((preview_cost * 2.0 * SR as f32) as usize)
                {
                    last_partial_len = buf.len();
                    if has_speech(vad.as_mut(), &buf) {
                        let t0 = Instant::now();
                        let text = transcribe(st, &buf, threads);
                        preview_cost = t0.elapsed().as_secs_f32();
                        if let Some(t) = text {
                            send(Event::Partial(t));
                        }
                    }
                }
            }
        })
        .expect("no se pudo crear el hilo de transcripción");
}

/// ¿Hay voz? (al menos ~100 ms con probabilidad > 0.5). Sin VAD cargado, siempre sí.
fn has_speech(vad: Option<&mut WhisperVadContext>, audio: &[f32]) -> bool {
    let Some(v) = vad else { return true };
    if v.detect_speech(audio).is_err() {
        return true;
    }
    v.probabilities().iter().filter(|&&p| p > 0.5).count() >= 3
}

fn load_vad(dir: &Path, send: &dyn Fn(Event)) -> Option<WhisperVadContext> {
    let path = ensure_file(dir, VAD_FILE, VAD_URL, "detector de voz (1 MB)", send).ok()?;
    let mut p = WhisperVadContextParams::new();
    p.set_n_threads(1);
    p.set_use_gpu(false);
    WhisperVadContext::new(&path.to_string_lossy(), p).ok()
}

fn rms(s: &[f32]) -> f32 {
    (s.iter().map(|x| x * x).sum::<f32>() / s.len().max(1) as f32).sqrt()
}

fn transcribe(state: &mut whisper_rs::WhisperState, audio: &[f32], threads: i32) -> Option<String> {
    let mut p = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    p.set_language(Some("en"));
    p.set_n_threads(threads.max(1));
    p.set_translate(false);
    p.set_no_context(true);
    p.set_single_segment(true);
    p.set_no_timestamps(true);
    p.set_print_special(false);
    p.set_print_progress(false);
    p.set_print_realtime(false);
    p.set_print_timestamps(false);
    p.set_suppress_blank(true);
    p.set_suppress_nst(true);
    p.set_temperature(0.0);
    p.set_no_speech_thold(0.6);
    // Whisper procesa ventanas de 30 s; limitar el contexto al largo real del audio
    // reduce el costo del encoder ~3x en frases cortas.
    let secs = audio.len() as f32 / SR as f32;
    let actx = (((secs + 1.5) * 50.0) as i32 + 63) / 64 * 64;
    p.set_audio_ctx(actx.clamp(256, 1500));

    // Whisper necesita al menos 1 s; rellenar con silencio si es más corto.
    let mut padded;
    let data = if audio.len() < SR + SR / 10 {
        padded = audio.to_vec();
        padded.resize(SR + SR / 10, 0.0);
        &padded[..]
    } else {
        audio
    };

    state.full(p, data).ok()?;
    let mut out = String::new();
    for seg in state.as_iter() {
        if seg.no_speech_probability() > 0.6 {
            continue;
        }
        if let Ok(s) = seg.to_str_lossy() {
            out.push_str(&s);
        }
    }
    clean(&out)
}

/// Quita etiquetas como [Music] o (laughs) y alucinaciones típicas de Whisper.
fn clean(raw: &str) -> Option<String> {
    let mut s = String::with_capacity(raw.len());
    let mut depth = 0i32;
    let mut star = false;
    for ch in raw.chars() {
        match ch {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = (depth - 1).max(0),
            '*' => star = !star,
            '♪' => {}
            _ if depth == 0 && !star => s.push(ch),
            _ => {}
        }
    }
    let t = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let key: String = t
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .to_lowercase();
    const JUNK: &[&str] = &[
        "", "you", "thank you", "thanks", "thank you very much", "thanks for watching",
        "thank you for watching", "thank you so much for watching", "bye", "okay",
        "please subscribe", "subtitles by the amaraorg community", "music", "um", "uh", "hmm", "mm", "mmhmm", "mhm", "uhhuh", "i",
    ];
    if JUNK.contains(&key.trim()) || key.trim().chars().all(|c| !c.is_alphanumeric()) {
        return None;
    }
    Some(t)
}

fn model_url(file: &str) -> String {
    format!("https://huggingface.co/ggerganov/whisper.cpp/resolve/main/{file}")
}

/// Descarga un archivo con curl.exe (incluido en Windows 10/11) si no existe.
pub fn ensure_file(dir: &Path, file: &str, url: &str, what: &str, send: &dyn Fn(Event)) -> Result<PathBuf, String> {
    let path = dir.join(file);
    if path.exists() {
        return Ok(path);
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("No se pudo crear {}: {e}", dir.display()))?;
    send(Event::Status(format!("Descargando {what}…")));
    let tmp = dir.join(format!("{file}.part"));
    let mut cmd = std::process::Command::new("curl.exe");
    cmd.args(["-L", "--fail", "--retry", "3", "-s", "-o"]).arg(&tmp).arg(url);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let ok = cmd.status().map(|s| s.success()).unwrap_or(false);
    if !ok {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "No se pudo descargar {file}. Descárgalo a mano de {url} y ponlo en {}",
            dir.display()
        ));
    }
    std::fs::rename(&tmp, &path).map_err(|e| format!("Error al guardar {file}: {e}"))?;
    Ok(path)
}
