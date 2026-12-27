//! The file format of an [`ItemList`]: a magic line, then a zstd stream. Its
//! first line is JSON the caller chose, to tell what the list is. One line per
//! item follows. It is the text the store holds, so nothing has to be parsed.
//! The caller decides where a file is kept and how long it is valid.
use crate::{
    item_list::{ItemList, CHUNK},
    item_store::{ItemStore, PendingEntry},
};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    io::{self, BufRead, BufReader, Write},
    sync::Arc,
};
use zstd::stream::{read::Decoder, write::Encoder};

const MAGIC: &[u8] = b"JSWCOPY2\n";
/// Fast and still small: items are mostly repeated field names and IDs.
const COMPRESSION_LEVEL: i32 = 3;

impl ItemList {
    /// Write the items to `file`, with what the caller notes `about` them, and
    /// return `file`. The store is locked for a few items at a time.
    pub fn save<W: Write>(&self, about: &impl Serialize, mut file: W) -> io::Result<W> {
        file.write_all(MAGIC)?;
        let mut out = Encoder::new(file, COMPRESSION_LEVEL)?;
        out.include_checksum(true)?;
        serde_json::to_writer(&mut out, about)?;
        out.write_all(b"\n")?;
        let store = self.store();
        for entries in self.entries().chunks(CHUNK) {
            for (item, _) in store.copy(entries) {
                out.write_all(&store.json(&item))?;
                out.write_all(b"\n")?;
            }
        }
        out.finish()
    }
}

/// The items of a file written by [`ItemList::save`].
pub struct SavedItems<R: BufRead>(BufReader<Decoder<'static, R>>);

impl<R: BufRead> SavedItems<R> {
    /// Also returns what was noted about the list. Check that before paying for
    /// [`Self::load`].
    pub fn open<T: DeserializeOwned>(mut file: R) -> io::Result<(T, Self)> {
        let mut magic = [0; MAGIC.len()];
        file.read_exact(&mut magic)?;
        if magic != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown format"));
        }
        let mut lines = BufReader::new(Decoder::with_buffer(file)?);
        let mut about = Vec::new();
        lines.read_until(b'\n', &mut about)?;
        Ok((serde_json::from_slice(&about)?, Self(lines)))
    }

    /// Read the items into `store`.
    pub fn load(self, store: &Arc<ItemStore>) -> io::Result<ItemList> {
        let mut list = ItemList::new(Arc::clone(store));
        let mut batch = Vec::new();
        for item in self.0.split(b'\n') {
            batch.push(PendingEntry {
                item: store.encode_json(item?),
                overlay: None,
                personal: None,
            });
            if batch.len() == CHUNK {
                list.intern_batch(std::mem::take(&mut batch));
            }
        }
        list.intern_batch(batch);
        Ok(list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{item_store::TRAINING_RECORDS, StoreStats};
    use serde_json::{json, Value};

    #[test]
    fn a_saved_list_keeps_its_items_and_what_was_noted_about_it() {
        let store = Arc::<ItemStore>::default();
        // Some records are compressed, some are not.
        let items = (0..TRAINING_RECORDS + 200).map(|n| {
            let mut item =
                json!({"Id": format!("{n:032x}"), "Type": "Movie", "Name": "two\nlines"});
            if n % 3 > 0 {
                item["UserData"] = json!({"Key": format!("key {n}")});
            }
            item
        });
        let mut list = ItemList::new(Arc::clone(&store));
        list.extend_values(items).unwrap();
        let file = list.save(&("films", 42), Vec::new()).unwrap();

        let (about, saved) = SavedItems::open::<(String, u32)>(file.as_slice()).unwrap();
        assert_eq!(about, ("films".to_owned(), 42));
        // The same records in the same store, and equal ones in another.
        let before = store.stats();
        let again = saved.load(&store).unwrap();
        assert_eq!(store.stats(), before);
        assert_eq!(again.len(), list.len());
        assert!((0..list.len()).all(|row| list.same_row(row, &again, row)));
        let other = Arc::<ItemStore>::default();
        let (_, saved) = SavedItems::open::<Value>(file.as_slice()).unwrap();
        let elsewhere = saved.load(&other).unwrap();
        let rendered = |list: &ItemList| list.store().render(list.entries());
        assert_eq!(rendered(&elsewhere), rendered(&list));
        drop(elsewhere);
        assert_eq!(other.stats(), StoreStats::default());

        // Damaged files are not taken for shorter ones.
        for damaged in [
            &b"JSWCAT1\n"[..],
            b"JSWCOPY2\nnot zstd",
            &file[..file.len() - 9],
        ] {
            let list = SavedItems::open::<Value>(damaged);
            assert!(list.and_then(|(_, saved)| saved.load(&other)).is_err());
        }
        assert_eq!(other.stats(), StoreStats::default());
    }
}
