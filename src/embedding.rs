use std::{
    collections::HashMap,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, ensure};
use safetensors::{Dtype, SafeTensors};
use sha2::{Digest, Sha256};
use unicode_categories::UnicodeCategories;
use unicode_normalization::UnicodeNormalization;

// These dimensions, token limits, and checksums belong to this released BGE model.
const DIM: usize = 384;
const HEADS: usize = 12;
const POSITIONS: usize = 512;
const INTERMEDIATE: usize = 1536;
const WEIGHTS_HASH: &str = "3c9f31665447c8911517620762200d2245a2518d6e7208acc78cd9db317e21ad";
const VOCAB_HASH: &str = "07eced375cec144d27c900241f3e339478dec958f92fddbc551f295c992038a3";
pub const CACHE_MODEL: &str = "BAAI/bge-small-en-v1.5@5c38ec7c405e:cls-wordpiece-v1";
pub const DEFAULT_PATH: &str = "data/models/bge-small-en-v1.5";
const QUERY_PREFIX: &str = "Represent this sentence for searching relevant passages: ";

pub struct Bge {
    stopping: AtomicBool,
    vocab: HashMap<String, usize>,
    words: Vec<f32>,
    positions: Vec<f32>,
    types: Vec<f32>,
    embedding_norm: Norm,
    layers: Vec<Layer>,
}

struct Layer {
    query: Linear,
    key: Linear,
    value: Linear,
    attention: Linear,
    attention_norm: Norm,
    intermediate: Linear,
    output: Linear,
    output_norm: Norm,
}

struct Norm {
    weight: Vec<f32>,
    bias: Vec<f32>,
}

struct Linear {
    weight: Vec<f32>,
    bias: Vec<f32>,
    input: usize,
}

impl Bge {
    pub fn load(directory: &Path) -> Result<Self> {
        let vocab_bytes =
            std::fs::read(directory.join("vocab.txt")).context("Read the BGE vocabulary")?;
        ensure!(
            hex::encode(Sha256::digest(&vocab_bytes)) == VOCAB_HASH,
            "Unexpected BGE vocabulary checksum"
        );
        let mut vocab = HashMap::new();
        for (index, word) in std::str::from_utf8(&vocab_bytes)?.lines().enumerate() {
            vocab.insert(word.to_owned(), index);
        }
        let bytes =
            std::fs::read(directory.join("model.safetensors")).context("Read the BGE weights")?;
        ensure!(
            hex::encode(Sha256::digest(&bytes)) == WEIGHTS_HASH,
            "Unexpected BGE weights checksum"
        );
        let weights = SafeTensors::deserialize(&bytes)?;
        let mut layers = Vec::with_capacity(HEADS);
        // The released encoder has twelve blocks. The BERT classification pooler is unused.
        for index in 0..12 {
            let p = format!("encoder.layer.{index}");
            layers.push(Layer {
                query: Linear::load(&weights, &format!("{p}.attention.self.query"), DIM, DIM)?,
                key: Linear::load(&weights, &format!("{p}.attention.self.key"), DIM, DIM)?,
                value: Linear::load(&weights, &format!("{p}.attention.self.value"), DIM, DIM)?,
                attention: Linear::load(
                    &weights,
                    &format!("{p}.attention.output.dense"),
                    DIM,
                    DIM,
                )?,
                attention_norm: Norm::load(&weights, &format!("{p}.attention.output.LayerNorm"))?,
                intermediate: Linear::load(
                    &weights,
                    &format!("{p}.intermediate.dense"),
                    DIM,
                    INTERMEDIATE,
                )?,
                output: Linear::load(&weights, &format!("{p}.output.dense"), INTERMEDIATE, DIM)?,
                output_norm: Norm::load(&weights, &format!("{p}.output.LayerNorm"))?,
            });
        }
        Ok(Self {
            stopping: AtomicBool::new(false),
            words: tensor(&weights, "embeddings.word_embeddings.weight", &[30522, DIM])?,
            positions: tensor(
                &weights,
                "embeddings.position_embeddings.weight",
                &[POSITIONS, DIM],
            )?,
            types: tensor(
                &weights,
                "embeddings.token_type_embeddings.weight",
                &[2, DIM],
            )?,
            embedding_norm: Norm::load(&weights, "embeddings.LayerNorm")?,
            vocab,
            layers,
        })
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
    }

    pub fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }

    fn check_running(&self) -> Result<()> {
        ensure!(!self.stopping(), "Search stopped during shutdown");
        Ok(())
    }

    // Search stores each passage independently so every part of a long document remains searchable.
    pub fn passages(&self, title: &str, body: &str) -> Result<Vec<Vec<f32>>> {
        let text = if body.trim().is_empty() {
            title.to_owned()
        } else {
            format!("{title}\n{body}")
        };
        self.embed(&text, false)
    }

    pub fn query(&self, query: &str) -> Result<Vec<Vec<f32>>> {
        self.embed(query, true)
    }

    fn embed(&self, text: &str, query: bool) -> Result<Vec<Vec<f32>>> {
        let tokens = self.tokenize(text)?;
        let prefix = if query {
            self.tokenize(QUERY_PREFIX)?
        } else {
            Vec::new()
        };
        let cls = self.vocab["[CLS]"];
        let sep = self.vocab["[SEP]"];
        // Two positions are occupied by BERT's required special tokens.
        let capacity = POSITIONS - 2 - prefix.len();
        let mut result = Vec::new();
        if tokens.is_empty() {
            return Ok(result);
        }
        for piece in tokens.chunks(capacity) {
            let mut sentence = Vec::with_capacity(piece.len() + prefix.len() + 2);
            sentence.push(cls);
            sentence.extend(&prefix);
            sentence.extend(piece);
            sentence.push(sep);
            result.push(self.forward(&sentence)?);
        }
        Ok(result)
    }

    fn tokenize(&self, text: &str) -> Result<Vec<usize>> {
        let mut words = Vec::new();
        let mut word = String::new();
        let flush = |word: &mut String, words: &mut Vec<usize>| {
            if !word.is_empty() {
                self.wordpiece(word, words);
                word.clear();
            }
        };
        for character in text.nfd().flat_map(char::to_lowercase) {
            self.check_running()?;
            if character.is_whitespace() {
                flush(&mut word, &mut words);
            } else if character.is_mark_nonspacing()
                || character.is_other_control()
                || character.is_other_format()
                || character == '\u{fffd}'
            {
                continue;
            } else if character.is_ascii_punctuation()
                || character.is_punctuation()
                || is_cjk(character)
            {
                flush(&mut word, &mut words);
                let mut unit = [0; 4]; // One UTF-8 scalar is at most four bytes.
                self.wordpiece(character.encode_utf8(&mut unit), &mut words);
            } else {
                word.push(character);
            }
        }
        flush(&mut word, &mut words);
        Ok(words)
    }

    fn wordpiece(&self, word: &str, output: &mut Vec<usize>) {
        if let Some(id) = self.vocab.get(word) {
            output.push(*id);
            return;
        }
        let unk = self.vocab["[UNK]"];
        let mut boundaries: Vec<_> = word.char_indices().map(|(index, _)| index).collect();
        // The published BERT WordPiece tokenizer encodes words longer than 100 characters as UNK.
        if boundaries.len() > 100 {
            output.push(unk);
            return;
        }
        boundaries.push(word.len());
        let start_size = output.len();
        let mut start = 0;
        let mut continuation = String::new();
        while start + 1 < boundaries.len() {
            let Some((end, id)) = ((start + 1)..boundaries.len()).rev().find_map(|end| {
                let piece = &word[boundaries[start]..boundaries[end]];
                if start == 0 {
                    self.vocab.get(piece).map(|id| (end, *id))
                } else {
                    continuation.clear();
                    continuation.push_str("##");
                    continuation.push_str(piece);
                    self.vocab.get(continuation.as_str()).map(|id| (end, *id))
                }
            }) else {
                output.truncate(start_size);
                output.push(unk);
                return;
            };
            output.push(id);
            start = end;
        }
    }

    fn forward(&self, token_ids: &[usize]) -> Result<Vec<f32>> {
        let sequence = token_ids.len();
        let mut matrix = zeros(sequence, DIM)?;
        for (position, id) in token_ids.iter().copied().enumerate() {
            for feature in 0..DIM {
                matrix[position * DIM + feature] = self.words[id * DIM + feature]
                    + self.positions[position * DIM + feature]
                    + self.types[feature];
            }
        }
        self.embedding_norm.apply(&mut matrix);
        // Check between expensive operations even within a single long passage.
        let project = |linear: &Linear, input: &[f32]| {
            self.check_running()?;
            linear.apply(input, sequence)
        };
        for layer in &self.layers {
            let q = project(&layer.query, &matrix)?;
            let k = project(&layer.key, &matrix)?;
            let v = project(&layer.value, &matrix)?;
            self.check_running()?;
            let attended = attention(&q, &k, &v, sequence)?;
            let mut next = project(&layer.attention, &attended)?;
            add(&mut next, &matrix);
            layer.attention_norm.apply(&mut next);
            let mut wide = project(&layer.intermediate, &next)?;
            for value in &mut wide {
                *value *= 0.5 * (1.0 + libm::erff(*value * std::f32::consts::FRAC_1_SQRT_2));
            }
            matrix = project(&layer.output, &wide)?;
            add(&mut matrix, &next);
            layer.output_norm.apply(&mut matrix);
        }
        matrix.truncate(DIM);
        let norm = matrix.iter().map(|value| value * value).sum::<f32>().sqrt();
        ensure!(
            norm.is_finite() && norm > 0.0,
            "BGE returned an invalid embedding"
        );
        for value in &mut matrix {
            *value /= norm;
        }
        Ok(matrix)
    }
}

fn is_cjk(ch: char) -> bool {
    matches!(ch as u32, 0x4e00..=0x9fff | 0x3400..=0x4dbf | 0x20000..=0x2a6df |
        0x2a700..=0x2b73f | 0x2b740..=0x2b81f | 0x2b820..=0x2ceaf | 0xf900..=0xfaff | 0x2f800..=0x2fa1f)
}

fn tensor(weights: &SafeTensors<'_>, key: &str, shape: &[usize]) -> Result<Vec<f32>> {
    let weights = weights
        .tensor(key)
        .with_context(|| format!("Read BGE tensor {key}"))?;
    ensure!(
        weights.shape() == shape && weights.dtype() == Dtype::F32,
        "Unexpected BGE tensor {key}"
    );
    let mut result = Vec::new();
    result.try_reserve_exact(weights.data().len() / size_of::<f32>())?;
    result.extend(
        weights
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(f32::from_le_bytes),
    );
    Ok(result)
}

fn zeros(rows: usize, columns: usize) -> Result<Vec<f32>> {
    let size = rows
        .checked_mul(columns)
        .context("Embedding matrix is too large")?;
    let mut result = Vec::new();
    result.try_reserve_exact(size)?;
    result.resize(size, 0.0);
    Ok(result)
}

fn add(left: &mut [f32], right: &[f32]) {
    for (a, b) in left.iter_mut().zip(right) {
        *a += b;
    }
}

impl Linear {
    fn load(weights: &SafeTensors<'_>, prefix: &str, input: usize, output: usize) -> Result<Self> {
        Ok(Self {
            weight: tensor(weights, &format!("{prefix}.weight"), &[output, input])?,
            bias: tensor(weights, &format!("{prefix}.bias"), &[output])?,
            input,
        })
    }

    fn apply(&self, input: &[f32], rows: usize) -> Result<Vec<f32>> {
        let columns = self.bias.len();
        let mut result = zeros(rows, columns)?;
        debug_assert_eq!(input.len(), rows * self.input);
        // The checked model shapes define the dimensions. Input and output are distinct,
        // contiguous row-major matrices, with the stored weight viewed as transposed.
        unsafe {
            matrixmultiply::sgemm(
                rows,
                self.input,
                columns,
                1.0,
                input.as_ptr(),
                self.input as isize,
                1,
                self.weight.as_ptr(),
                1,
                self.input as isize,
                0.0,
                result.as_mut_ptr(),
                columns as isize,
                1,
            );
        }
        for values in result.chunks_exact_mut(columns) {
            add(values, &self.bias);
        }
        Ok(result)
    }
}

impl Norm {
    fn load(weights: &SafeTensors<'_>, prefix: &str) -> Result<Self> {
        Ok(Self {
            weight: tensor(weights, &format!("{prefix}.weight"), &[DIM])?,
            bias: tensor(weights, &format!("{prefix}.bias"), &[DIM])?,
        })
    }

    fn apply(&self, input: &mut [f32]) {
        for row in input.as_chunks_mut::<DIM>().0 {
            let mean = row.iter().sum::<f32>() / DIM as f32;
            let variance = row.iter().map(|value| (value - mean).powi(2)).sum::<f32>() / DIM as f32;
            let inverse = (variance + 1e-12).sqrt().recip();
            for (index, value) in row.iter_mut().enumerate() {
                *value = (*value - mean) * inverse * self.weight[index] + self.bias[index];
            }
        }
    }
}

fn attention(query: &[f32], key: &[f32], value: &[f32], length: usize) -> Result<Vec<f32>> {
    let head_size = DIM / HEADS;
    let mut scores = zeros(length, length)?;
    let mut result = zeros(length, DIM)?;
    debug_assert!(
        query.len() == length * DIM && key.len() == query.len() && value.len() == query.len()
    );
    for head in 0..HEADS {
        let offset = head * head_size;
        // Each head is a disjoint span of every row in the original contiguous tensors.
        unsafe {
            matrixmultiply::sgemm(
                length,
                head_size,
                length,
                (head_size as f32).sqrt().recip(),
                query.as_ptr().add(offset),
                DIM as isize,
                1,
                key.as_ptr().add(offset),
                1,
                DIM as isize,
                0.0,
                scores.as_mut_ptr(),
                length as isize,
                1,
            );
        }
        for row in scores.chunks_exact_mut(length) {
            let peak = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let mut total = 0.0;
            for score in row.iter_mut() {
                *score = (*score - peak).exp();
                total += *score;
            }
            for score in row {
                *score /= total;
            }
        }
        // The output is the equally sized, disjoint head span in each output row.
        unsafe {
            matrixmultiply::sgemm(
                length,
                length,
                head_size,
                1.0,
                scores.as_ptr(),
                length as isize,
                1,
                value.as_ptr().add(offset),
                DIM as isize,
                1,
                0.0,
                result.as_mut_ptr().add(offset),
                DIM as isize,
                1,
            );
        }
    }
    Ok(result)
}
