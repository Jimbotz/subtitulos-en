//! Tokenizador Unigram (SentencePiece) mínimo para Opus-MT, leído de su tokenizer.json.
//! Reemplaza al crate `tokenizers`, que para este vocabulario de 65 mil piezas ocupaba ~50 MB
//! de RAM; esto ocupa unos pocos. Solo cubre lo que usa Marian: sin normalizador, separar por
//! espacios, "▁" al inicio de cada palabra, Viterbi por palabra y `</s>` al final.

use std::collections::HashMap;

const SPACE: char = '\u{2581}'; // ▁
const EOS: u32 = 0;
/// Tokens especiales que no se muestran al decodificar: </s>, <unk>, <pad>.
const SPECIAL: [u32; 3] = [0, 1, 65000];

pub struct Unigram {
    piece: HashMap<String, (u32, f32)>,
    by_id: Vec<String>,
    /// largo máximo de una pieza, en caracteres
    max_chars: usize,
    unk: u32,
    unk_score: f32,
}

impl Unigram {
    pub fn from_json(json: &str) -> Result<Self, String> {
        let v: serde_json::Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
        let model = &v["model"];
        if model["type"] != "Unigram" {
            return Err("tokenizer.json no es Unigram".into());
        }
        let vocab = model["vocab"].as_array().ok_or("tokenizer.json sin vocab")?;
        let mut piece = HashMap::with_capacity(vocab.len());
        let mut by_id = Vec::with_capacity(vocab.len());
        let (mut max_chars, mut min_score) = (1, 0f32);
        for (id, e) in vocab.iter().enumerate() {
            let p = e[0].as_str().ok_or("pieza inválida")?;
            let score = e[1].as_f64().unwrap_or(0.0) as f32;
            max_chars = max_chars.max(p.chars().count());
            min_score = min_score.min(score);
            piece.insert(p.to_string(), (id as u32, score));
            by_id.push(p.to_string());
        }
        let unk = model["unk_id"].as_u64().unwrap_or(1) as u32;
        // como SentencePiece: un carácter desconocido cuesta 10 menos que la peor pieza
        Ok(Self { piece, by_id, max_chars, unk, unk_score: min_score - 10.0 })
    }

    pub fn encode(&self, text: &str) -> Vec<u32> {
        let mut ids = Vec::new();
        for word in text.split_whitespace() {
            let w = format!("{SPACE}{word}");
            let bounds: Vec<usize> = w.char_indices().map(|(i, _)| i).chain([w.len()]).collect();
            let n = bounds.len() - 1;
            // best[j] = (puntaje, inicio, id) del mejor corte que termina en el carácter j
            let mut best = vec![(f32::NEG_INFINITY, 0usize, 0u32); n + 1];
            best[0].0 = 0.0;
            for i in 0..n {
                let base = best[i].0;
                if base == f32::NEG_INFINITY {
                    continue;
                }
                let mut single = false;
                for j in i + 1..=n.min(i + self.max_chars) {
                    if let Some(&(id, score)) = self.piece.get(&w[bounds[i]..bounds[j]]) {
                        single |= j == i + 1;
                        if base + score > best[j].0 {
                            best[j] = (base + score, i, id);
                        }
                    }
                }
                if !single && base + self.unk_score > best[i + 1].0 {
                    best[i + 1] = (base + self.unk_score, i, self.unk);
                }
            }
            let mut word_ids = Vec::new();
            let mut j = n;
            while j > 0 {
                let (_, i, id) = best[j];
                // varios desconocidos seguidos cuentan como uno, igual que SentencePiece
                if !(id == self.unk && word_ids.last() == Some(&self.unk)) {
                    word_ids.push(id);
                }
                j = i;
            }
            ids.extend(word_ids.into_iter().rev());
        }
        ids.push(EOS);
        ids
    }

    pub fn decode(&self, ids: &[u32]) -> String {
        let mut s = String::new();
        for &id in ids {
            if !SPECIAL.contains(&id) {
                if let Some(p) = self.by_id.get(id as usize) {
                    s.push_str(p);
                }
            }
        }
        s.replace(SPACE, " ").trim().to_string()
    }
}

#[cfg(test)]
mod tests {
    /// Ids verificados contra el crate `tokenizers` (dio lo mismo en 1135 frases reales).
    #[test]
    fn como_sentencepiece() {
        let json = std::fs::read_to_string("target/release/modelos/opus-mt-en-es/tokenizer.json");
        let Ok(json) = json else { return }; // el modelo se descarga en el primer uso
        let t = super::Unigram::from_json(&json).unwrap();
        let ids = t.encode("Hey, are you coming to the raid tonight? \u{1F600}");
        assert_eq!(ids, [1068, 2, 53, 40, 1873, 13, 5, 24211, 5668, 21, 25, 2, 0]);
        // el tokenizer.json dice unk_id = 2, que es ","; el crate `tokenizers` hace lo mismo
        assert_eq!(t.decode(&ids), "Hey, are you coming to the raid tonight? ,");
    }
}
