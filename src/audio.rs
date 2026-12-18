//! Captura del audio que suena en el PC (WASAPI loopback) y conversión a 16 kHz mono.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream};
use std::sync::mpsc::Sender;

pub const TARGET_RATE: u32 = 16_000;

/// Abre el dispositivo de salida por defecto en modo loopback.
/// Cada bloque recibido se manda ya convertido a 16 kHz mono por `tx`.
pub fn start_loopback(tx: Sender<Vec<f32>>) -> Result<(Stream, String), String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or("No hay dispositivo de salida de audio")?;
    let name = device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "Salida por defecto".into());
    let supported = device
        .default_output_config()
        .map_err(|e| format!("No se pudo leer el formato de audio: {e}"))?;
    let channels = supported.channels() as usize;
    let rate = supported.sample_rate();
    let format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();

    let mut rs = Resampler::new(rate, channels);
    let err_fn = |e| eprintln!("error de audio: {e}");

    macro_rules! build {
        ($t:ty, $conv:expr) => {{
            let tx = tx.clone();
            let mut tmp: Vec<f32> = Vec::new();
            device.build_input_stream::<$t, _, _>(
                config.clone(),
                move |data: &[$t], _| {
                    tmp.clear();
                    tmp.extend(data.iter().map($conv));
                    let out = rs.process(&tmp);
                    if !out.is_empty() {
                        let _ = tx.send(out);
                    }
                },
                err_fn,
                None,
            )
        }};
    }

    let stream = match format {
        SampleFormat::F32 => build!(f32, |s: &f32| *s),
        SampleFormat::I16 => build!(i16, |s: &i16| *s as f32 / 32768.0),
        SampleFormat::I32 => build!(i32, |s: &i32| *s as f32 / 2147483648.0),
        SampleFormat::U16 => build!(u16, |s: &u16| (*s as f32 - 32768.0) / 32768.0),
        f => return Err(format!("Formato de audio no soportado: {f}")),
    }
    .map_err(|e| format!("No se pudo abrir la captura del sistema: {e}"))?;
    stream
        .play()
        .map_err(|e| format!("No se pudo iniciar la captura: {e}"))?;
    Ok((stream, name))
}

/// Mezcla a mono y remuestrea a 16 kHz (promedio por bloques + interpolación lineal).
/// Para voz es suficiente y prácticamente no gasta CPU.
struct Resampler {
    channels: usize,
    step: f64, // muestras de entrada por muestra de salida
    pos: f64,
    prev: f32,
    // filtro paso-bajo simple de un polo para reducir aliasing al bajar de 48k a 16k
    lp: f32,
    alpha: f32,
}

impl Resampler {
    fn new(in_rate: u32, channels: usize) -> Self {
        let step = in_rate as f64 / TARGET_RATE as f64;
        let cutoff = 7000.0f32;
        let dt = 1.0 / in_rate as f32;
        let rc = 1.0 / (2.0 * std::f32::consts::PI * cutoff);
        Self {
            channels: channels.max(1),
            step,
            pos: 0.0,
            prev: 0.0,
            lp: 0.0,
            alpha: dt / (rc + dt),
        }
    }

    fn process(&mut self, interleaved: &[f32]) -> Vec<f32> {
        let frames = interleaved.len() / self.channels;
        let mut out = Vec::with_capacity((frames as f64 / self.step) as usize + 2);
        for f in 0..frames {
            let base = f * self.channels;
            let mut s = 0.0;
            for c in 0..self.channels {
                s += interleaved[base + c];
            }
            s /= self.channels as f32;
            self.lp += self.alpha * (s - self.lp);
            let cur = self.lp;
            // emitir todas las muestras de salida que caen entre prev y cur
            while self.pos <= 1.0 {
                let t = self.pos as f32;
                out.push(self.prev + (cur - self.prev) * t);
                self.pos += self.step;
            }
            self.pos -= 1.0;
            self.prev = cur;
        }
        out
    }
}
