//! Bytes of a data file

use std::{fmt, fs::File, io, io::Read, ops::Deref, ops::Range, path::Path, sync::Arc};

use memmap2::Mmap;

use crate::bare::{BareDecoder, BareError};

/// Bytes of a data file, or of a part of it, cheap to clone.
///
/// A file is mapped rather than read: every program loads the input method,
/// and the pages of a mapped file are shared by all of them.
#[derive(Clone)]
pub(crate) struct Blob {
    source: Source,
    range: Range<usize>,
}

#[derive(Clone)]
enum Source {
    Mapped(Arc<Mmap>),
    Owned(Arc<Vec<u8>>),
}

impl Blob {
    pub(crate) fn open<P: AsRef<Path>>(path: P) -> io::Result<Blob> {
        let file = File::open(path)?;
        // SAFETY: the installer replaces the dictionaries with new files; no
        // one writes to them in place.
        #[allow(unsafe_code)]
        let map = unsafe { Mmap::map(&file)? };
        Ok(Blob {
            range: 0..map.len(),
            source: Source::Mapped(Arc::new(map)),
        })
    }
    pub(crate) fn from_reader<R: Read>(mut reader: R) -> io::Result<Blob> {
        let mut buf = vec![];
        reader.read_to_end(&mut buf)?;
        Ok(Blob::from(buf))
    }
    /// The next `len` bytes of `decoder`, which has to be decoding this blob.
    pub(crate) fn take(
        &self,
        decoder: &mut BareDecoder<&[u8]>,
        len: usize,
    ) -> Result<Blob, BareError> {
        let start = self.range.end - decoder.remaining();
        decoder.skip_exact(len)?;
        Ok(Blob {
            source: self.source.clone(),
            range: start..start + len,
        })
    }
    /// The bytes as little-endian `u32`s: the `index`-th.
    pub(crate) fn u32_at(&self, index: usize) -> Option<u32> {
        let bytes = self.get(index * 4..index * 4 + 4)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    }
}

impl From<Vec<u8>> for Blob {
    fn from(buf: Vec<u8>) -> Self {
        Blob {
            range: 0..buf.len(),
            source: Source::Owned(Arc::new(buf)),
        }
    }
}

impl Default for Blob {
    fn default() -> Self {
        Blob::from(vec![])
    }
}

impl Deref for Blob {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        let bytes: &[u8] = match &self.source {
            Source::Mapped(map) => map,
            Source::Owned(buf) => buf,
        };
        &bytes[self.range.clone()]
    }
}

impl fmt::Debug for Blob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Blob({} bytes)", self.len())
    }
}
