//! Compact binary encoding of [`Tokenized`] documents for the per-book token cache.
//!
//! Layout (all integers little-endian unless noted):
//! - 8-byte magic `TARATOK\0`
//! - `u32` [`TOKEN_CACHE_VERSION`]
//! - `u8` spelling code (`0` none, `1` modern, `2` Soewandi, `3` Van Ophuijsen)
//! - `u64` paragraphs, `u64` characters
//! - varint sentence count, varint vocabulary count
//! - vocabulary: varint byte length + UTF-8 token bytes, in first-seen order
//! - sentences: varint token count + varint vocabulary ids
//!
//! Per-book vocabulary deduplication keeps the cache much smaller than repeated token strings: identical tokens are
//! stored once and every occurrence is a one- or two-byte id. Decoding validates the magic, version, every length and
//! index against the remaining input, UTF-8, the spelling code and trailing bytes, returning an error for any damaged
//! or truncated file so the caller falls back to tokenizing the OCR HTML.

use rustc_hash::FxHashMap;

use crate::constants::TOKEN_CACHE_VERSION;
use crate::orthography::Spelling;
use crate::text::Tokenized;

pub const MAGIC: &[u8; 8] = b"TARATOK\0";

fn write_varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], String> {
        let end = self
            .position
            .checked_add(count)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(|| "truncated token cache".to_owned())?;
        let slice = &self.bytes[self.position..end];
        self.position = end;
        Ok(slice)
    }

    fn byte(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, String> {
        let bytes: [u8; 4] = self.take(4)?.try_into().expect("fixed length");
        Ok(u32::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64, String> {
        let bytes: [u8; 8] = self.take(8)?.try_into().expect("fixed length");
        Ok(u64::from_le_bytes(bytes))
    }

    fn varint(&mut self) -> Result<u64, String> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            if shift == 63 && byte > 1 {
                return Err("token cache varint overflow".to_owned());
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err("token cache varint overflow".to_owned())
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.position
    }
}

fn spelling_code(spelling: Option<Spelling>) -> u8 {
    match spelling {
        None => 0,
        Some(Spelling::Modern) => 1,
        Some(Spelling::Soewandi) => 2,
        Some(Spelling::VanOphuijsen) => 3,
    }
}

fn spelling_from_code(code: u8) -> Result<Option<Spelling>, String> {
    match code {
        0 => Ok(None),
        1 => Ok(Some(Spelling::Modern)),
        2 => Ok(Some(Spelling::Soewandi)),
        3 => Ok(Some(Spelling::VanOphuijsen)),
        other => Err(format!("unknown token cache spelling code {other}")),
    }
}

/// Encode a tokenized document compactly.
pub fn encode(document: &Tokenized) -> Vec<u8> {
    let mut vocab: Vec<&str> = Vec::new();
    let mut ids: FxHashMap<&str, u32> = FxHashMap::default();
    for sentence in &document.sentences {
        for token in sentence {
            if !ids.contains_key(token.as_str()) {
                let id = vocab.len() as u32;
                ids.insert(token.as_str(), id);
                vocab.push(token.as_str());
            }
        }
    }
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&TOKEN_CACHE_VERSION.to_le_bytes());
    out.push(spelling_code(document.spelling));
    out.extend_from_slice(&document.paragraphs.to_le_bytes());
    out.extend_from_slice(&document.characters.to_le_bytes());
    write_varint(document.sentences.len() as u64, &mut out);
    write_varint(vocab.len() as u64, &mut out);
    for token in vocab {
        write_varint(token.len() as u64, &mut out);
        out.extend_from_slice(token.as_bytes());
    }
    for sentence in &document.sentences {
        write_varint(sentence.len() as u64, &mut out);
        for token in sentence {
            write_varint(u64::from(ids[token.as_str()]), &mut out);
        }
    }
    out
}

/// Decode a cache payload, rejecting bad magic/version, truncated data and out-of-bounds lengths or ids.
pub fn decode(bytes: &[u8]) -> Result<Tokenized, String> {
    let mut reader = Reader { bytes, position: 0 };
    if reader.take(MAGIC.len())? != MAGIC {
        return Err("token cache magic mismatch".to_owned());
    }
    let version = reader.u32()?;
    if version != TOKEN_CACHE_VERSION {
        return Err(format!(
            "token cache version {version}, expected {TOKEN_CACHE_VERSION}"
        ));
    }
    let spelling = spelling_from_code(reader.byte()?)?;
    let paragraphs = reader.u64()?;
    let characters = reader.u64()?;
    let sentence_count = usize::try_from(reader.varint()?)
        .map_err(|_| "token cache sentence count out of range".to_owned())?;
    let vocab_count = usize::try_from(reader.varint()?)
        .map_err(|_| "token cache vocabulary count out of range".to_owned())?;
    if vocab_count > reader.remaining() {
        return Err("token cache vocabulary count exceeds input".to_owned());
    }
    let mut vocab: Vec<String> = Vec::with_capacity(vocab_count);
    for _ in 0..vocab_count {
        let length = usize::try_from(reader.varint()?)
            .map_err(|_| "token cache token length out of range".to_owned())?;
        let raw = reader.take(length)?;
        let token = std::str::from_utf8(raw)
            .map_err(|_| "token cache token is not valid UTF-8".to_owned())?;
        vocab.push(token.to_owned());
    }
    if sentence_count > reader.remaining() {
        return Err("token cache sentence count exceeds input".to_owned());
    }
    let mut sentences: Vec<Vec<String>> = Vec::with_capacity(sentence_count);
    for _ in 0..sentence_count {
        let token_count = usize::try_from(reader.varint()?)
            .map_err(|_| "token cache token count out of range".to_owned())?;
        if token_count > reader.remaining() {
            return Err("token cache token count exceeds input".to_owned());
        }
        let mut tokens = Vec::with_capacity(token_count);
        for _ in 0..token_count {
            let id = usize::try_from(reader.varint()?)
                .map_err(|_| "token cache token id out of range".to_owned())?;
            let token = vocab
                .get(id)
                .ok_or_else(|| "token cache token id out of bounds".to_owned())?;
            tokens.push(token.clone());
        }
        sentences.push(tokens);
    }
    if reader.remaining() != 0 {
        return Err("trailing bytes in token cache".to_owned());
    }
    Ok(Tokenized {
        sentences,
        paragraphs,
        characters,
        spelling,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::tokenize;

    #[test]
    fn roundtrip_preserves_non_ascii_tokens_counts_and_spelling() {
        let document = Tokenized {
            sentences: vec![
                vec!["sosio-ekonomi".to_owned(), "café".to_owned()],
                vec!["東京".to_owned(), "İSTANBUL".to_lowercase()],
            ],
            paragraphs: 7,
            characters: 123_456,
            spelling: Some(Spelling::VanOphuijsen),
        };
        let decoded = decode(&encode(&document)).unwrap();
        assert_eq!(decoded.sentences, document.sentences);
        assert_eq!(decoded.paragraphs, 7);
        assert_eq!(decoded.characters, 123_456);
        assert_eq!(decoded.spelling, Some(Spelling::VanOphuijsen));

        let old = tokenize(&format!(
            "<p>{} djalan tjerita {}</p>",
            "kata ".repeat(300),
            "oentoek ".repeat(5)
        ));
        let decoded = decode(&encode(&old)).unwrap();
        assert_eq!(decoded.sentences, old.sentences);
        assert_eq!(decoded.paragraphs, old.paragraphs);
        assert_eq!(decoded.characters, old.characters);
        assert_eq!(decoded.spelling, Some(Spelling::VanOphuijsen));

        let empty = tokenize("<p></p>");
        let decoded = decode(&encode(&empty)).unwrap();
        assert!(decoded.sentences.is_empty());
        assert_eq!(decoded.spelling, None);
    }

    #[test]
    fn decode_rejects_damaged_payloads() {
        let document = tokenize("<p>Satu dua tiga.</p>");
        let encoded = encode(&document);
        assert!(decode(&encoded).is_ok());

        let mut corrupt = encoded.clone();
        corrupt[0] ^= 0xff;
        assert!(decode(&corrupt).is_err());

        let mut version = encoded.clone();
        let version_offset = MAGIC.len();
        version[version_offset..version_offset + 4]
            .copy_from_slice(&(TOKEN_CACHE_VERSION + 1).to_le_bytes());
        assert!(decode(&version).is_err());

        assert!(decode(&encoded[..encoded.len() - 1]).is_err());
        assert!(decode(&[]).is_err());

        let mut bad_spelling = encoded.clone();
        bad_spelling[MAGIC.len() + 4] = 9;
        assert!(decode(&bad_spelling).is_err());

        let mut trailing = encoded;
        trailing.push(0);
        assert!(decode(&trailing).is_err());
    }

    #[test]
    fn decode_rejects_out_of_bounds_ids_and_lengths() {
        let document = Tokenized {
            sentences: vec![vec!["satu".to_owned()]],
            paragraphs: 1,
            characters: 4,
            spelling: Some(Spelling::Modern),
        };
        let mut encoded = encode(&document);
        // Last byte is the single token id (0); point it past the one-entry vocabulary.
        *encoded.last_mut().unwrap() = 1;
        assert!(decode(&encoded).is_err());

        let document = Tokenized {
            sentences: vec![vec!["satu".to_owned()]],
            paragraphs: 1,
            characters: 4,
            spelling: None,
        };
        let mut encoded = encode(&document);
        // Overwrite the vocabulary length varint (header is 8 + 4 + 1 + 8 + 8 + two count varints; both counts are 1).
        let vocab_length_offset = MAGIC.len() + 4 + 1 + 8 + 8 + 1 + 1;
        encoded[vocab_length_offset] = 200;
        assert!(decode(&encoded).is_err());
    }
}
