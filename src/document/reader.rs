//! Borrowed reader for the binary document format (ADR 0008).
//!
//! `DocumentRef::parse` validates the whole tree once. After that the views
//! (`ObjectRef`, `ArrayRef`, `Value`) only borrow the buffer and never
//! allocate; their accessors use `.get()` and return `Option`, they do not
//! check the bytes again (a failure would mean a bug, and yields `None`).

use std::cmp::Ordering;

use super::{DocumentError, FORMAT_VERSION, MAX_DEPTH, MAX_DOCUMENT_SIZE, Uuid};

pub(super) const HEADER: usize = 8;
pub(super) const ENTRY: usize = 15;

pub(super) const TAG_NULL: u8 = 0;
pub(super) const TAG_BOOL: u8 = 1;
pub(super) const TAG_INT64: u8 = 2;
pub(super) const TAG_FLOAT64: u8 = 3;
pub(super) const TAG_STRING: u8 = 4;
pub(super) const TAG_BINARY: u8 = 5;
pub(super) const TAG_ARRAY: u8 = 6;
pub(super) const TAG_OBJECT: u8 = 7;
pub(super) const TAG_UUID: u8 = 8;
pub(super) const TAG_DATETIME: u8 = 9;

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    let bytes = b.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes(bytes.try_into().ok()?))
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    let bytes = b.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

/// `b[off..off + len]` with every step checked.
fn range(b: &[u8], off: u32, len: u32) -> Option<&[u8]> {
    let start = usize::try_from(off).ok()?;
    let end = start.checked_add(usize::try_from(len).ok()?)?;
    b.get(start..end)
}

/// One 15-byte table entry (offsets are relative to the container).
#[derive(Clone, Copy)]
struct Entry {
    tag: u8,
    key_len: u32,
    key_off: u32,
    value_off: u32,
    value_len: u32,
}

/// A container slice (`len | count | table | keys | values`) and its count.
#[derive(Debug, Clone, Copy)]
struct Container<'a> {
    buf: &'a [u8],
    count: usize,
}

impl<'a> Container<'a> {
    fn new(buf: &'a [u8]) -> Option<Self> {
        let count = usize::try_from(u32_at(buf, 4)?).ok()?;
        Some(Self { buf, count })
    }

    fn entry(&self, i: usize) -> Option<Entry> {
        if i >= self.count {
            return None;
        }
        let off = HEADER.checked_add(i.checked_mul(ENTRY)?)?;
        let e = self.buf.get(off..off.checked_add(ENTRY)?)?;
        Some(Entry {
            tag: *e.first()?,
            key_len: u32::from(u16_at(e, 1)?),
            key_off: u32_at(e, 3)?,
            value_off: u32_at(e, 7)?,
            value_len: u32_at(e, 11)?,
        })
    }

    fn key(&self, e: &Entry) -> Option<&'a [u8]> {
        range(self.buf, e.key_off, e.key_len)
    }

    fn value(&self, e: &Entry) -> Option<Value<'a>> {
        let v = range(self.buf, e.value_off, e.value_len)?;
        Some(match e.tag {
            TAG_NULL => Value::Null,
            TAG_BOOL => Value::Bool(*v.first()? != 0),
            TAG_INT64 => Value::Int64(i64::from_le_bytes(v.try_into().ok()?)),
            TAG_FLOAT64 => Value::Float64(f64::from_le_bytes(v.try_into().ok()?)),
            TAG_STRING => Value::String(std::str::from_utf8(v).ok()?),
            TAG_BINARY => Value::Binary(v),
            TAG_ARRAY => Value::Array(ArrayRef(Self::new(v)?)),
            TAG_OBJECT => Value::Object(ObjectRef(Self::new(v)?)),
            TAG_UUID => Value::Uuid(Uuid::from_bytes(v.try_into().ok()?)),
            TAG_DATETIME => Value::Datetime(i64::from_le_bytes(v.try_into().ok()?)),
            _ => return None,
        })
    }
}

/// A borrowed value. Named `Value` to avoid a clash with `btree::node::ValueRef`.
///
/// No `PartialEq`: the bytes are not canonical (ADR 0008), so comparing
/// containers must compare values (see `document::order`).
#[derive(Debug, Clone, Copy)]
pub enum Value<'a> {
    /// Tag 0.
    Null,
    /// Tag 1.
    Bool(bool),
    /// Tag 2.
    Int64(i64),
    /// Tag 3.
    Float64(f64),
    /// Tag 4, validated UTF-8.
    String(&'a str),
    /// Tag 5, raw bytes.
    Binary(&'a [u8]),
    /// Tag 6.
    Array(ArrayRef<'a>),
    /// Tag 7.
    Object(ObjectRef<'a>),
    /// Tag 8.
    Uuid(Uuid),
    /// Tag 9, milliseconds since the Unix epoch.
    Datetime(i64),
}

impl Value<'_> {
    /// The ADR 0008 type name of this value (one of [`TYPE_NAMES`](super::TYPE_NAMES)).
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Bool(_) => "bool",
            Value::Int64(_) => "int64",
            Value::Float64(_) => "float64",
            Value::String(_) => "string",
            Value::Binary(_) => "binary",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
            Value::Uuid(_) => "uuid",
            Value::Datetime(_) => "datetime",
        }
    }
}

/// A validated object: entries sorted by key bytes, no duplicates.
#[derive(Debug, Clone, Copy)]
pub struct ObjectRef<'a>(Container<'a>);

/// A validated array: element `i` is entry `i`.
#[derive(Debug, Clone, Copy)]
pub struct ArrayRef<'a>(Container<'a>);

impl<'a> ObjectRef<'a> {
    /// Number of fields.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.0.count
    }

    /// True when there are no fields.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.count == 0
    }

    /// The value of `key`, by binary search over the sorted entries.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<Value<'a>> {
        let (mut lo, mut hi) = (0usize, self.0.count);
        while lo < hi {
            let mid = lo.saturating_add(hi.saturating_sub(lo) / 2);
            let e = self.0.entry(mid)?;
            match self.0.key(&e)?.cmp(key.as_bytes()) {
                Ordering::Less => lo = mid.saturating_add(1),
                Ordering::Greater => hi = mid,
                Ordering::Equal => return self.0.value(&e),
            }
        }
        None
    }

    /// Follows a dotted path such as `"a.b.2.c"`. A segment is a key on an
    /// object; on an array it must be all digits and indexes the array. No
    /// fan-out over arrays (filters use `query::path::visit_path` for that).
    #[must_use]
    pub fn get_path(&self, path: &str) -> Option<Value<'a>> {
        let mut segments = path.split('.');
        let mut cur = self.get(segments.next()?)?;
        for seg in segments {
            cur = match cur {
                Value::Object(o) => o.get(seg)?,
                Value::Array(a) => {
                    if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    a.get(seg.parse().ok()?)?
                }
                _ => return None,
            };
        }
        Some(cur)
    }

    /// Fields in key order.
    #[must_use]
    pub const fn iter(&self) -> ObjectIter<'a> {
        ObjectIter { c: self.0, i: 0 }
    }
}

impl<'a> ArrayRef<'a> {
    /// Number of elements.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.0.count
    }

    /// True when there are no elements.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.count == 0
    }

    /// Element `index`, O(1).
    #[must_use]
    pub fn get(&self, index: usize) -> Option<Value<'a>> {
        self.0.value(&self.0.entry(index)?)
    }

    /// Elements in index order.
    #[must_use]
    pub const fn iter(&self) -> ArrayIter<'a> {
        ArrayIter { c: self.0, i: 0 }
    }
}

impl<'a> IntoIterator for &ObjectRef<'a> {
    type Item = (&'a str, Value<'a>);
    type IntoIter = ObjectIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &ArrayRef<'a> {
    type Item = Value<'a>;
    type IntoIter = ArrayIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Iterator over `(key, value)` of an [`ObjectRef`].
#[derive(Debug, Clone)]
pub struct ObjectIter<'a> {
    c: Container<'a>,
    i: usize,
}

impl<'a> Iterator for ObjectIter<'a> {
    type Item = (&'a str, Value<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        let e = self.c.entry(self.i)?;
        self.i = self.i.saturating_add(1);
        let key = std::str::from_utf8(self.c.key(&e)?).ok()?;
        Some((key, self.c.value(&e)?))
    }
}

/// Iterator over the elements of an [`ArrayRef`].
#[derive(Debug, Clone)]
pub struct ArrayIter<'a> {
    c: Container<'a>,
    i: usize,
}

impl<'a> Iterator for ArrayIter<'a> {
    type Item = Value<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let e = self.c.entry(self.i)?;
        self.i = self.i.saturating_add(1);
        self.c.value(&e)
    }
}

/// A validated document: a version byte and a root object, borrowed from `'a`.
#[derive(Debug, Clone, Copy)]
pub struct DocumentRef<'a> {
    bytes: &'a [u8],
    root: ObjectRef<'a>,
}

impl<'a> DocumentRef<'a> {
    /// Validates the whole tree once (every rule of ADR 0008) and returns a view.
    ///
    /// # Errors
    /// `TooLarge`, `Truncated`, `BadVersion`, `BadTag`, `InvalidUtf8`,
    /// `DuplicateKey`, `TooDeep` or `Malformed`, see each check below.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, DocumentError> {
        if bytes.len() > MAX_DOCUMENT_SIZE {
            return Err(DocumentError::TooLarge);
        }
        let (&version, rest) = bytes.split_first().ok_or(DocumentError::Truncated)?;
        if version != FORMAT_VERSION {
            return Err(DocumentError::BadVersion(version));
        }
        check_container(rest, 1, true)?;
        let c = Container::new(rest).ok_or(DocumentError::Truncated)?;
        Ok(Self {
            bytes,
            root: ObjectRef(c),
        })
    }

    /// The encoded bytes this view was parsed from.
    #[must_use]
    pub const fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// The root object.
    #[must_use]
    pub const fn root(&self) -> ObjectRef<'a> {
        self.root
    }

    /// The `_id` field, if present and a uuid.
    #[must_use]
    pub fn id(&self) -> Option<Uuid> {
        match self.root.get("_id")? {
            Value::Uuid(u) => Some(u),
            _ => None,
        }
    }
}

/// Checks one container. `buf` is exactly the container's bytes.
fn check_container(buf: &[u8], depth: usize, is_object: bool) -> Result<(), DocumentError> {
    if depth > MAX_DEPTH {
        return Err(DocumentError::TooDeep);
    }
    let len = usize::try_from(u32_at(buf, 0).ok_or(DocumentError::Truncated)?)
        .map_err(|_| DocumentError::TooLarge)?;
    match len.cmp(&buf.len()) {
        Ordering::Greater => return Err(DocumentError::Truncated),
        Ordering::Less => return Err(DocumentError::Malformed("trailing bytes after container")),
        Ordering::Equal => {}
    }
    let c = Container::new(buf).ok_or(DocumentError::Truncated)?;
    let table_end = c
        .count
        .checked_mul(ENTRY)
        .and_then(|t| t.checked_add(HEADER))
        .ok_or(DocumentError::Truncated)?;
    if table_end > buf.len() {
        return Err(DocumentError::Truncated);
    }
    let mut prev: Option<&[u8]> = None;
    for i in 0..c.count {
        let e = c.entry(i).ok_or(DocumentError::Truncated)?;
        let key = c.key(&e).ok_or(DocumentError::Truncated)?;
        let val = range(buf, e.value_off, e.value_len).ok_or(DocumentError::Truncated)?;
        std::str::from_utf8(key).map_err(|_| DocumentError::InvalidUtf8)?;
        if is_object {
            if let Some(p) = prev {
                match p.cmp(key) {
                    Ordering::Less => {}
                    Ordering::Equal => return Err(DocumentError::DuplicateKey),
                    Ordering::Greater => {
                        return Err(DocumentError::Malformed("object keys not sorted"));
                    }
                }
            }
            prev = Some(key);
        } else if !key.is_empty() {
            return Err(DocumentError::Malformed("array key not empty"));
        }
        check_value(e.tag, val, depth)?;
    }
    Ok(())
}

fn check_value(tag: u8, val: &[u8], depth: usize) -> Result<(), DocumentError> {
    let fixed = |n: usize| {
        if val.len() == n {
            Ok(())
        } else {
            Err(DocumentError::Malformed(
                "wrong length for fixed-width value",
            ))
        }
    };
    match tag {
        TAG_NULL => fixed(0),
        TAG_BOOL => {
            fixed(1)?;
            if val.first().is_some_and(|&b| b > 1) {
                return Err(DocumentError::Malformed("bool is not 0 or 1"));
            }
            Ok(())
        }
        TAG_INT64 | TAG_FLOAT64 | TAG_DATETIME => fixed(8),
        TAG_UUID => fixed(16),
        TAG_STRING => std::str::from_utf8(val)
            .map(|_| ())
            .map_err(|_| DocumentError::InvalidUtf8),
        TAG_BINARY => Ok(()),
        TAG_ARRAY | TAG_OBJECT => {
            let nested_len = u32_at(val, 0).ok_or(DocumentError::Truncated)?;
            if usize::try_from(nested_len).ok() != Some(val.len()) {
                return Err(DocumentError::Malformed(
                    "nested length differs from value_len",
                ));
            }
            check_container(val, depth.saturating_add(1), tag == TAG_OBJECT)
        }
        other => Err(DocumentError::BadTag(other)),
    }
}
