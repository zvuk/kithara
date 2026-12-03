use js_sys::{Function, Uint8Array};
use wasm_bindgen::{JsValue, prelude::wasm_bindgen};

use crate::{Decoder, Event, Limits, PackPin};

/// Preserve the original host number instead of wrapping it at the integer ABI.
fn bound(value: f64) -> Result<u32, JsValue> {
    value
        .to_string()
        .parse()
        .map_err(|_| JsValue::from_str("pack bounds must be unsigned 32-bit integers"))
}

/// Browser adapter for the same bounded Rust reader used by native applications.
/// Entry callback: `(path, size, undefined)`; data: `(null, offset, Uint8Array)`.
/// Callback data belongs to the host and is at most one supplied input chunk.
#[wasm_bindgen]
pub struct WebDecoder {
    reader: Option<Decoder>,
    scratch: Vec<u8>,
}

#[wasm_bindgen]
impl WebDecoder {
    /// Construct with a trusted archive identity and resource limits.
    ///
    /// # Errors
    /// Rejects invalid digests or archive lengths outside the limits.
    #[wasm_bindgen(constructor)]
    pub fn new(
        length: f64,
        sha256: &Uint8Array,
        entries: f64,
        entry_bytes: f64,
        payload_bytes: f64,
    ) -> Result<Self, JsValue> {
        if sha256.length() != 32 {
            return Err(JsValue::from_str("expected 32-byte SHA-256"));
        }
        let mut digest = [0; 32];
        sha256.copy_to(&mut digest);
        let pin = PackPin {
            sha256: digest,
            byte_length: u64::from(bound(length)?),
        };
        Ok(Self {
            reader: Some(
                Decoder::new(
                    pin,
                    Limits {
                        entries: bound(entries)? as usize,
                        entry_bytes: u64::from(bound(entry_bytes)?),
                        payload_bytes: u64::from(bound(payload_bytes)?),
                    },
                )
                .map_err(|e| JsValue::from_str(&e.to_string()))?,
            ),
            scratch: vec![0; 64 * 1024],
        })
    }

    /// Admit only complete transfers matching a trusted length and 32-byte SHA-256.
    ///
    /// # Errors
    /// A malformed pin, failed reader or incomplete/corrupt pack is rejected.
    pub fn finish(&mut self) -> Result<(), JsValue> {
        let reader = self
            .reader
            .take()
            .ok_or_else(|| JsValue::from_str("closed pack reader"))?;
        reader
            .finish()
            .map(|_| ())
            .map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Deliver at most 65536 bytes per call; callback errors invalidate the transfer.
    ///
    /// # Errors
    /// Rejects oversized chunks, malformed framing and callback failures.
    pub fn push(&mut self, input: &Uint8Array, emit: &Function) -> Result<(), JsValue> {
        let mut reader = self
            .reader
            .take()
            .ok_or_else(|| JsValue::from_str("closed pack reader"))?;
        let length = input.length() as usize;
        if length > self.scratch.len() {
            return Err(JsValue::from_str("pack chunk exceeds 64 KiB"));
        }
        input.copy_to(&mut self.scratch[..length]);
        let mut bytes = &self.scratch[..length];
        while !bytes.is_empty() {
            match reader
                .next(&mut bytes)
                .map_err(|e| JsValue::from_str(&e.to_string()))?
            {
                Some(Event::Entry(entry)) => {
                    let size = u32::try_from(entry.range.end - entry.range.start)
                        .map_err(|_| JsValue::from_str("entry exceeds web limit"))?;
                    emit.call3(
                        &JsValue::UNDEFINED,
                        &JsValue::from_str(&entry.path),
                        &JsValue::from(size),
                        &JsValue::UNDEFINED,
                    )?;
                }
                Some(Event::Data { offset, bytes }) => {
                    let offset = u32::try_from(offset)
                        .map_err(|_| JsValue::from_str("offset exceeds web limit"))?;
                    emit.call3(
                        &JsValue::UNDEFINED,
                        &JsValue::NULL,
                        &JsValue::from(offset),
                        &Uint8Array::from(bytes),
                    )?;
                }
                None => {}
            }
        }
        self.reader = Some(reader);
        Ok(())
    }
}
