//! Streaming builder for the binary document format (ADR 0008).
//!
//! Values are written straight into the caller's `Vec<u8>`, in insertion
//! order. The entry table of a container is only known when the container is
//! closed, so `end` sorts the pending entries, builds table plus key area in a
//! scratch buffer and splices it in right after the 8-byte header, shifting
//! every `value_off` by the inserted size. Offsets are relative to the start
//! of their own container, so nested containers never need patching.
//!
//! After any error the builder state is unspecified (it never panics, but the
//! output is not a valid document): discard `out`.

use super::reader::{
    ENTRY, HEADER, TAG_ARRAY, TAG_BINARY, TAG_BOOL, TAG_DATETIME, TAG_FLOAT64, TAG_INT64, TAG_NULL,
    TAG_OBJECT, TAG_STRING, TAG_UUID,
};
use super::{DocumentError, FORMAT_VERSION, MAX_DEPTH, MAX_DOCUMENT_SIZE, Uuid, Value};

/// An open container.
struct Frame {
    /// Absolute index of the container's first byte in `out`.
    start: usize,
    is_object: bool,
    /// First pending entry / first scratch key byte that belong to it.
    entries_start: usize,
    keys_start: usize,
}

/// An entry waiting for its container to close.
struct Pending {
    tag: u8,
    /// Range of the key inside the `keys` scratch (empty in arrays).
    key_start: usize,
    key_len: u16,
    /// Relative to the container start, before the table is inserted.
    value_off: u32,
    value_len: u32,
}

fn key_of<'k>(keys: &'k [u8], e: &Pending) -> &'k [u8] {
    let end = e.key_start.saturating_add(usize::from(e.key_len));
    keys.get(e.key_start..end).unwrap_or_default()
}

const fn room(doc_len: usize, extra: usize) -> Result<(), DocumentError> {
    match doc_len.checked_add(extra) {
        Some(n) if n <= MAX_DOCUMENT_SIZE => Ok(()),
        _ => Err(DocumentError::TooLarge),
    }
}

fn to_u32(n: usize) -> Result<u32, DocumentError> {
    u32::try_from(n).map_err(|_| DocumentError::TooLarge)
}

/// Builds one document into a caller-owned buffer.
///
/// Call `key` before every value inside an object, `begin_object` /
/// `begin_array` ... `end` for nested containers, and `finish` last.
pub struct DocumentBuilder<'a> {
    out: &'a mut Vec<u8>,
    /// Where this document starts in `out` (it may append after other bytes).
    base: usize,
    frames: Vec<Frame>,
    entries: Vec<Pending>,
    keys: Vec<u8>,
    /// Scratch for the table + key area of the container being closed.
    table: Vec<u8>,
    pending_key: Option<(usize, u16)>,
}

impl<'a> DocumentBuilder<'a> {
    /// Appends the version byte and opens the root object at the end of `out`.
    /// Existing bytes are kept; size limits count from this call.
    pub fn new(out: &'a mut Vec<u8>) -> Self {
        let base = out.len();
        out.push(FORMAT_VERSION);
        let start = out.len();
        out.extend_from_slice(&[0; HEADER]);
        Self {
            out,
            base,
            frames: vec![Frame {
                start,
                is_object: true,
                entries_start: 0,
                keys_start: 0,
            }],
            entries: Vec::new(),
            keys: Vec::new(),
            table: Vec::new(),
            pending_key: None,
        }
    }

    /// Sets the key of the next value (objects only).
    ///
    /// # Errors
    /// `Builder` if not in an object, a key is already pending, or the key is
    /// longer than `u16::MAX` bytes.
    pub fn key(&mut self, key: &str) -> Result<(), DocumentError> {
        if !self.frames.last().is_some_and(|f| f.is_object) {
            return Err(DocumentError::Builder("key outside an object"));
        }
        if self.pending_key.is_some() {
            return Err(DocumentError::Builder("two keys in a row"));
        }
        let len = u16::try_from(key.len())
            .map_err(|_| DocumentError::Builder("key longer than 65535 bytes"))?;
        self.pending_key = Some((self.keys.len(), len));
        self.keys.extend_from_slice(key.as_bytes());
        Ok(())
    }

    /// Adds a null.
    ///
    /// # Errors
    /// See the module rules: misuse or a limit.
    pub fn null(&mut self) -> Result<(), DocumentError> {
        self.scalar(TAG_NULL, &[])
    }

    /// Adds a bool.
    ///
    /// # Errors
    /// Misuse or a limit.
    pub fn bool(&mut self, v: bool) -> Result<(), DocumentError> {
        self.scalar(TAG_BOOL, &[u8::from(v)])
    }

    /// Adds an int64.
    ///
    /// # Errors
    /// Misuse or a limit.
    pub fn int64(&mut self, v: i64) -> Result<(), DocumentError> {
        self.scalar(TAG_INT64, &v.to_le_bytes())
    }

    /// Adds a float64 (any bit pattern, NaN included).
    ///
    /// # Errors
    /// Misuse or a limit.
    pub fn float64(&mut self, v: f64) -> Result<(), DocumentError> {
        self.scalar(TAG_FLOAT64, &v.to_le_bytes())
    }

    /// Adds a string.
    ///
    /// # Errors
    /// Misuse or a limit.
    pub fn string(&mut self, v: &str) -> Result<(), DocumentError> {
        self.scalar(TAG_STRING, v.as_bytes())
    }

    /// Adds binary data.
    ///
    /// # Errors
    /// Misuse or a limit.
    pub fn binary(&mut self, v: &[u8]) -> Result<(), DocumentError> {
        self.scalar(TAG_BINARY, v)
    }

    /// Adds a UUID.
    ///
    /// # Errors
    /// Misuse or a limit.
    pub fn uuid(&mut self, v: Uuid) -> Result<(), DocumentError> {
        self.scalar(TAG_UUID, v.as_bytes())
    }

    /// Adds a datetime (milliseconds since the Unix epoch).
    ///
    /// # Errors
    /// Misuse or a limit.
    pub fn datetime(&mut self, ms: i64) -> Result<(), DocumentError> {
        self.scalar(TAG_DATETIME, &ms.to_le_bytes())
    }

    /// Opens a nested object.
    ///
    /// # Errors
    /// Misuse, `TooDeep` or `TooLarge`.
    pub fn begin_object(&mut self) -> Result<(), DocumentError> {
        self.begin(TAG_OBJECT)
    }

    /// Opens a nested array.
    ///
    /// # Errors
    /// Misuse, `TooDeep` or `TooLarge`.
    pub fn begin_array(&mut self) -> Result<(), DocumentError> {
        self.begin(TAG_ARRAY)
    }

    /// Copies a borrowed value (scalar, array or object) as the next value.
    ///
    /// Containers are rebuilt through `begin_*`/`key`/`end`, so every builder
    /// rule and limit applies. Inside an object call `key` first.
    ///
    /// # Errors
    /// Misuse, `TooDeep`, `TooLarge` or `DuplicateKey`.
    pub fn value(&mut self, v: Value<'_>) -> Result<(), DocumentError> {
        match v {
            Value::Null => self.null(),
            Value::Bool(x) => self.bool(x),
            Value::Int64(x) => self.int64(x),
            Value::Float64(x) => self.float64(x),
            Value::String(x) => self.string(x),
            Value::Binary(x) => self.binary(x),
            Value::Uuid(x) => self.uuid(x),
            Value::Datetime(x) => self.datetime(x),
            Value::Array(arr) => {
                self.begin_array()?;
                for item in &arr {
                    self.value(item)?;
                }
                self.end()
            }
            Value::Object(obj) => {
                self.begin_object()?;
                for (k, item) in &obj {
                    self.key(k)?;
                    self.value(item)?;
                }
                self.end()
            }
        }
    }

    /// Closes the innermost nested container (never the root: use `finish`).
    ///
    /// # Errors
    /// `Builder` if nothing nested is open or a key is pending, `DuplicateKey`
    /// or `TooLarge`.
    pub fn end(&mut self) -> Result<(), DocumentError> {
        if self.frames.len() <= 1 {
            return Err(DocumentError::Builder("end without an open container"));
        }
        self.close()
    }

    /// Closes the root and returns the document length in bytes (version byte
    /// included, bytes before the document not counted).
    ///
    /// # Errors
    /// `Builder` if containers are still open or a key is pending,
    /// `DuplicateKey` or `TooLarge`.
    pub fn finish(mut self) -> Result<usize, DocumentError> {
        if self.frames.len() != 1 {
            return Err(DocumentError::Builder("finish with open containers"));
        }
        self.close()?;
        Ok(self.doc_len())
    }

    const fn doc_len(&self) -> usize {
        self.out.len().saturating_sub(self.base)
    }

    const fn check_room(&self, extra: usize) -> Result<(), DocumentError> {
        room(self.doc_len(), extra)
    }

    /// Registers a pending entry whose value starts at the end of `out`.
    fn start_entry(&mut self, tag: u8, value_len: usize, room: usize) -> Result<(), DocumentError> {
        let frame = self
            .frames
            .last()
            .ok_or(DocumentError::Builder("document already finished"))?;
        let (key_start, key_len) = if frame.is_object {
            self.pending_key
                .take()
                .ok_or(DocumentError::Builder("value without a key in an object"))?
        } else {
            (self.keys.len(), 0)
        };
        let value_off = to_u32(self.out.len().saturating_sub(frame.start))?;
        self.check_room(room)?;
        self.entries.push(Pending {
            tag,
            key_start,
            key_len,
            value_off,
            value_len: to_u32(value_len)?,
        });
        Ok(())
    }

    fn scalar(&mut self, tag: u8, bytes: &[u8]) -> Result<(), DocumentError> {
        self.start_entry(tag, bytes.len(), bytes.len())?;
        self.out.extend_from_slice(bytes);
        Ok(())
    }

    fn begin(&mut self, tag: u8) -> Result<(), DocumentError> {
        if self.frames.len() >= MAX_DEPTH {
            return Err(DocumentError::TooDeep);
        }
        self.start_entry(tag, 0, HEADER)?; // value_len is patched by `close`
        self.frames.push(Frame {
            start: self.out.len(),
            is_object: tag == TAG_OBJECT,
            entries_start: self.entries.len(),
            keys_start: self.keys.len(),
        });
        self.out.extend_from_slice(&[0; HEADER]);
        Ok(())
    }

    /// Pops the innermost frame, sorts its entries (objects), splices the
    /// table and key area after its header and fills `len` and `count`.
    fn close(&mut self) -> Result<(), DocumentError> {
        if self.pending_key.is_some() {
            return Err(DocumentError::Builder("key without a value"));
        }
        let frame = self
            .frames
            .pop()
            .ok_or(DocumentError::Builder("no open container"))?;
        let doc_len = self.doc_len();
        let ents = self
            .entries
            .get_mut(frame.entries_start..)
            .ok_or(DocumentError::Builder("entry stack out of sync"))?;
        let keys = self.keys.as_slice();
        if frame.is_object {
            ents.sort_by(|a, b| key_of(keys, a).cmp(key_of(keys, b)));
            if ents
                .windows(2)
                .any(|w| matches!(w, [a, b] if key_of(keys, a) == key_of(keys, b)))
            {
                return Err(DocumentError::DuplicateKey);
            }
        }
        let table_len = ents
            .len()
            .checked_mul(ENTRY)
            .ok_or(DocumentError::TooLarge)?;
        let keys_len: usize = ents.iter().map(|e| usize::from(e.key_len)).sum();
        let inserted = table_len
            .checked_add(keys_len)
            .ok_or(DocumentError::TooLarge)?;
        let shift = to_u32(inserted)?;
        room(doc_len, inserted)?;

        self.table.clear();
        let mut key_off = HEADER.saturating_add(table_len);
        for e in ents.iter() {
            self.table.push(e.tag);
            self.table.extend_from_slice(&e.key_len.to_le_bytes());
            self.table
                .extend_from_slice(&to_u32(key_off)?.to_le_bytes());
            let value_off = e
                .value_off
                .checked_add(shift)
                .ok_or(DocumentError::TooLarge)?;
            self.table.extend_from_slice(&value_off.to_le_bytes());
            self.table.extend_from_slice(&e.value_len.to_le_bytes());
            key_off = key_off.saturating_add(usize::from(e.key_len));
        }
        for e in ents.iter() {
            self.table.extend_from_slice(key_of(keys, e));
        }
        let count = to_u32(ents.len())?;

        let at = frame.start.saturating_add(HEADER);
        drop(self.out.splice(at..at, self.table.iter().copied()));
        let len = to_u32(self.out.len().saturating_sub(frame.start))?;
        let header = self
            .out
            .get_mut(frame.start..at)
            .ok_or(DocumentError::Builder("header out of range"))?;
        let (len_bytes, count_bytes) = header.split_at_mut(4);
        len_bytes.copy_from_slice(&len.to_le_bytes());
        count_bytes.copy_from_slice(&count.to_le_bytes());

        self.entries.truncate(frame.entries_start);
        self.keys.truncate(frame.keys_start);
        if !self.frames.is_empty() {
            // The parent's entry for this container is now the last one.
            self.entries
                .last_mut()
                .ok_or(DocumentError::Builder("entry stack out of sync"))?
                .value_len = len;
        }
        Ok(())
    }
}
