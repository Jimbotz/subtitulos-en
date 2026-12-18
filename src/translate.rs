//! Traducción inglés → español en CPU con Opus-MT (Marian, ONNX int8) sobre ONNX Runtime.
//! Solo se traducen las líneas finales, en un hilo aparte con prioridad baja.

use crate::asr::{ensure_file, Event};
use crate::spm::Unigram;
use ort::session::Session;
use ort::value::Tensor;
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender};

const REPO: &str = "https://huggingface.co/Xenova/opus-mt-en-es/resolve/main";
/// (archivo local, ruta en el repo)
const FILES: [(&str, &str); 3] = [
    ("encoder_model_quantized.onnx", "onnx/encoder_model_quantized.onnx"),
    ("decoder_model_quantized.onnx", "onnx/decoder_model_quantized.onnx"),
    ("tokenizer.json", "tokenizer.json"),
];
const EOS: i64 = 0;
const PAD: i64 = 65000; // también es el token de inicio del decodificador
const DIR: &str = "opus-mt-en-es";

pub struct Translator {
    enc: Session,
    dec: Session,
    tok: Unigram,
}

impl Translator {
    pub fn load(models_dir: &Path, send: &dyn Fn(Event)) -> Result<Self, String> {
        let dir = models_dir.join(DIR);
        for (file, remote) in FILES {
            ensure_file(&dir, file, &format!("{REPO}/{remote}"), "traductor (113 MB, solo la primera vez)", send)?;
        }
        let env = ort::init().build().map_err(|e| e.to_string())?;
        let session = |f: &str| -> Result<Session, String> {
            let fail = |e: &dyn std::fmt::Display| format!("{f}: {e}");
            Session::builder(&env)
                .map_err(|e| fail(&e))?
                .with_intra_threads(2)
                .map_err(|e| fail(&e))?
                // Cada frase tiene otro largo: con la arena y el patrón de memoria ONNX Runtime reserva
                // por cada forma hasta un tope de ~+500 MB. Sin ellos: ~50% más lento, mucha menos RAM.
                .with_execution_providers([ort::ep::CPU::default().with_arena_allocator(false).build()])
                .map_err(|e| fail(&e))?
                .with_memory_pattern(false)
                .map_err(|e| fail(&e))?
                .commit_from_file(dir.join(f))
                .map_err(|e| fail(&e))
        };
        let json = std::fs::read_to_string(dir.join("tokenizer.json")).map_err(|e| e.to_string())?;
        Ok(Self {
            enc: session(FILES[0].0)?,
            dec: session(FILES[1].0)?,
            tok: Unigram::from_json(&json)?,
        })
    }

    /// Marian se salta oraciones cuando le llegan varias juntas: se traduce una por una.
    pub fn translate(&mut self, text: &str) -> Result<String, String> {
        let mut out = Vec::new();
        for s in sentences(text) {
            out.push(self.translate_one(s)?);
        }
        Ok(out.join(" "))
    }

    fn translate_one(&mut self, text: &str) -> Result<String, String> {
        let err = |e: ort::Error| e.to_string();
        let ids: Vec<i64> = self.tok.encode(text).into_iter().map(i64::from).collect();
        let n = ids.len();
        let mask = vec![1i64; n];

        let out = self
            .enc
            .run(ort::inputs![
                "input_ids" => Tensor::from_array(([1, n], ids)).map_err(err)?,
                "attention_mask" => Tensor::from_array(([1, n], mask.clone())).map_err(err)?,
            ])
            .map_err(err)?;
        let (_, hidden) = out["last_hidden_state"].try_extract_tensor::<f32>().map_err(err)?;
        let hidden = hidden.to_vec();
        drop(out);
        let d = hidden.len() / n;

        // Búsqueda voraz. ponytail: sin caché de atención (recalcula el prefijo en cada paso);
        // en frases de subtítulo (<40 tokens) sale barato. Usar decoder_with_past si se traducen textos largos.
        let mut gen = vec![PAD];
        for _ in 0..(n * 2 + 8).min(200) {
            let t = gen.len();
            let out = self
                .dec
                .run(ort::inputs![
                    "input_ids" => Tensor::from_array(([1, t], gen.clone())).map_err(err)?,
                    "encoder_attention_mask" => Tensor::from_array(([1, n], mask.clone())).map_err(err)?,
                    "encoder_hidden_states" => Tensor::from_array(([1, n, d], hidden.clone())).map_err(err)?,
                ])
                .map_err(err)?;
            let (shape, logits) = out["logits"].try_extract_tensor::<f32>().map_err(err)?;
            let vocab = shape[2] as usize;
            let last = &logits[(t - 1) * vocab..t * vocab];
            let next = last
                .iter()
                .enumerate()
                .filter(|&(i, _)| i as i64 != PAD)
                .fold((0usize, f32::MIN), |a, (i, &v)| if v > a.1 { (i, v) } else { a })
                .0 as i64;
            if next == EOS {
                break;
            }
            gen.push(next);
        }
        let ids: Vec<u32> = gen[1..].iter().map(|&i| i as u32).collect();
        Ok(self.tok.decode(&ids))
    }
}

/// Corta después de '.', '?', '!' o '…' seguidos de espacio.
fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut prev_end = false;
    for (i, c) in text.char_indices() {
        if prev_end && c.is_whitespace() {
            out.push(text[start..i].trim());
            start = i;
        }
        prev_end = matches!(c, '.' | '?' | '!' | '…');
    }
    out.push(text[start..].trim());
    out.retain(|s| !s.is_empty());
    out
}

/// Hilo traductor: recibe (id de línea, texto) y responde Event::Translated(id, texto).
/// El modelo se carga (y descarga) con el primer pedido, así no gasta RAM si no se usa.
pub fn spawn(models_dir: std::path::PathBuf, rx: Receiver<(u64, String)>, ev: Sender<Event>, wake: impl Fn() + Send + 'static) {
    std::thread::Builder::new()
        .name("traductor".into())
        .spawn(move || {
            below_normal_thread();
            // los avisos de descarga van como TrStatus para no pisar el estado del reconocimiento
            let send = |e: Event| {
                let e = match e {
                    Event::Status(s) => Event::TrStatus(Some(s)),
                    e => e,
                };
                let _ = ev.send(e);
                wake();
            };
            let mut tr: Option<Translator> = None;
            let mut failed = false;
            while let Ok((id, text)) = rx.recv() {
                if text.is_empty() {
                    tr = None;
                    failed = false;
                    continue;
                }
                if tr.is_none() && !failed {
                    match Translator::load(&models_dir, &send) {
                        Ok(t) => {
                            tr = Some(t);
                            send(Event::TrStatus(None));
                        }
                        Err(e) => {
                            failed = true;
                            send(Event::TrStatus(Some(format!("Traductor no disponible: {e}"))));
                        }
                    }
                }
                if let Some(t) = tr.as_mut() {
                    if let Ok(es) = t.translate(&text) {
                        send(Event::Translated(id, es));
                    }
                }
            }
        })
        .expect("no se pudo crear el hilo de traducción");
}

#[cfg(windows)]
fn below_normal_thread() {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThread() -> isize;
        fn SetThreadPriority(thread: isize, priority: i32) -> i32;
    }
    // SAFETY: pseudo-handle del hilo actual, siempre válido.
    unsafe {
        SetThreadPriority(GetCurrentThread(), -1); // THREAD_PRIORITY_BELOW_NORMAL
    }
}
#[cfg(not(windows))]
fn below_normal_thread() {}

#[cfg(test)]
mod tests {
    #[test]
    fn corta_oraciones() {
        assert_eq!(super::sentences("Can you push mid? Their jungler is top. Go!"), ["Can you push mid?", "Their jungler is top.", "Go!"]);
        assert_eq!(super::sentences("It costs 3.5 dollars"), ["It costs 3.5 dollars"]);
        assert_eq!(super::sentences("  "), Vec::<&str>::new());
    }
}
