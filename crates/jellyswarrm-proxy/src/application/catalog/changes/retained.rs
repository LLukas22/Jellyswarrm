//! Optional merge inputs. These stay under the viewer's exact snapshot key,
//! in memory only. Limit the compressed output while encoding, so an oversized
//! source falls back to a normal fetch without allocating another full listing.
use crate::protocol::models::ItemsResponseVariants;
use std::{
    io::{self, Write},
    sync::Arc,
};

#[derive(Clone)]
pub(super) struct Source {
    data: Arc<[u8]>,
}

impl Source {
    pub(super) fn encode(response: &ItemsResponseVariants, limit: usize) -> Option<Self> {
        Self::write(limit, |writer| Ok(serde_json::to_writer(writer, response)?))
    }

    /// Keep the backends' own names. Reuse presents the items again, which
    /// would add a second server label.
    pub(super) fn encode_listing(
        listing: &super::super::item_store::StoredListing,
        limit: usize,
        counted: bool,
    ) -> Option<Self> {
        Self::write(limit, |writer| {
            if counted {
                writer.write_all(b"{\"Items\":")?;
            }
            listing.write_unpresented_items(&mut *writer)?;
            if counted {
                write!(
                    writer,
                    ",\"TotalRecordCount\":{},\"StartIndex\":0}}",
                    listing.len()
                )?;
            }
            Ok(())
        })
    }

    fn write(limit: usize, write: impl FnOnce(&mut dyn Write) -> io::Result<()>) -> Option<Self> {
        if limit == 0 {
            return None;
        }
        let encoder = zstd::stream::write::Encoder::new(
            Limited {
                bytes: Vec::new(),
                limit,
            },
            1,
        )
        .ok()?;
        let mut writer = io::BufWriter::new(encoder);
        write(&mut writer).ok()?;
        Some(Self {
            data: writer.into_inner().ok()?.finish().ok()?.bytes.into(),
        })
    }

    pub(super) fn size(&self) -> usize {
        self.data.len()
    }

    pub(super) fn decode(&self) -> Option<ItemsResponseVariants> {
        let reader = zstd::stream::read::Decoder::new(self.data.as_ref()).ok()?;
        serde_json::from_reader(io::BufReader::new(reader)).ok()
    }
}

struct Limited {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for Limited {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > self.limit - self.bytes.len() {
            return Err(io::ErrorKind::StorageFull.into());
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
