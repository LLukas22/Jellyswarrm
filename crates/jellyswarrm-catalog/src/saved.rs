//! The file format of a listing: a magic line, then a zstd stream holding one
//! JSON header line and the items as one JSON array. The caller decides where
//! a file is kept, how long it is valid and which key identifies it.
use crate::{ItemStore, StoredListing};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    sync::Arc,
};

const MAGIC: &[u8] = b"JSWCAT1\n";
/// Fast and still small: listings are mostly repeated field names and IDs.
const COMPRESSION_LEVEL: i32 = 3;

#[derive(Serialize, Deserialize)]
struct Header {
    key: String,
    built_at: u64,
    envelope: Option<serde_json::Map<String, serde_json::Value>>,
}

impl StoredListing {
    /// Write the listing to `file`, identified by `key`, and return `file`.
    /// `built_at` is in seconds since the Unix epoch.
    pub fn save<W: Write>(&self, key: &str, built_at: u64, mut file: W) -> io::Result<W> {
        file.write_all(MAGIC)?;
        let mut encoder = zstd::stream::write::Encoder::new(file, COMPRESSION_LEVEL)?;
        serde_json::to_writer(
            &mut encoder,
            &Header {
                key: key.to_owned(),
                built_at,
                envelope: self.envelope().cloned(),
            },
        )?;
        encoder.write_all(b"\n")?;
        self.write_items(&mut encoder)?;
        encoder.finish()
    }
}

/// A file written by [`StoredListing::save`], opened up to its header. Check
/// the key and age before paying for [`Self::load`].
pub struct SavedListing<R: BufRead> {
    header: Header,
    items: BufReader<zstd::stream::read::Decoder<'static, R>>,
}

impl<R: BufRead> SavedListing<R> {
    pub fn open(mut file: R) -> io::Result<Self> {
        let mut magic = [0; MAGIC.len()];
        file.read_exact(&mut magic)?;
        if magic != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown format"));
        }
        let mut items = BufReader::new(zstd::stream::read::Decoder::with_buffer(file)?);
        let mut header = String::new();
        items.read_line(&mut header)?;
        Ok(Self {
            header: serde_json::from_str(&header)?,
            items,
        })
    }

    pub fn key(&self) -> &str {
        &self.header.key
    }

    /// Seconds since the Unix epoch.
    pub fn built_at(&self) -> u64 {
        self.header.built_at
    }

    /// Read the items into `store`.
    pub fn load(mut self, store: &Arc<ItemStore>) -> io::Result<StoredListing> {
        // Parsing from memory is about twice as fast as from a reader, and
        // the compressed form keeps the buffer short-lived.
        let mut items = Vec::new();
        self.items.read_to_end(&mut items)?;
        store
            .read_listing(self.header.envelope, &items)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Pagination;
    use serde_json::json;

    #[test]
    fn a_saved_listing_keeps_its_identity_envelope_and_items() {
        let store = Arc::<ItemStore>::default();
        let response = json!({
            "Items": [{"Id": "a", "Type": "Movie", "UserData": {"Played": true}}, {"Id": "b"}],
            "TotalRecordCount": 2, "StartIndex": 0
        });
        let listing = store.store_json(response.clone()).unwrap();
        let file = listing.save("key", 42, Vec::new()).unwrap();
        assert!(file.starts_with(b"JSWCAT1\n"));
        // The format earlier releases wrote.
        let text = zstd::decode_all(&file[MAGIC.len()..]).unwrap();
        let (header, items) = std::str::from_utf8(&text)
            .unwrap()
            .split_once('\n')
            .unwrap();
        assert_eq!(
            header,
            r#"{"key":"key","built_at":42,"envelope":{"StartIndex":0,"TotalRecordCount":2}}"#
        );
        assert_eq!(
            items,
            r#"[{"Id":"a","Type":"Movie","UserData":{"Played":true}},{"Id":"b"}]"#
        );

        let saved = SavedListing::open(file.as_slice()).unwrap();
        assert_eq!((saved.key(), saved.built_at()), ("key", 42));
        let restored = saved.load(&Arc::default()).unwrap();
        assert_eq!(restored.page(Pagination::unbounded()), response);

        assert!(SavedListing::open(b"JSWCAT0\n".as_slice()).is_err());
        assert!(SavedListing::open(b"JSWCAT1\nnot zstd".as_slice()).is_err());
    }
}
