//! What one viewer did with the items of a listing.
//!
//! A listing holds its items as somebody gets them who never touched any. This
//! is the thin layer on top: the rows that are different for a viewer, and the
//! few things that follow from them, worked out when somebody asks.
use crate::{rows::Orders, search::NextEpisode};
use jellyswarrm_media::PersonalData;
use std::sync::{Arc, OnceLock};

#[derive(Default)]
pub(crate) struct Personal {
    /// Sorted by row.
    rows: Box<[(u32, Arc<PersonalData>)]>,
    /// Orders that depend on what the viewer played.
    pub(crate) orders: Orders,
    /// Rows in progress, the last played first. `None` inside if the listing
    /// does not tell.
    pub(crate) resume: OnceLock<Option<Box<[u32]>>>,
    pub(crate) video_resume: OnceLock<Option<Box<[u32]>>>,
    pub(crate) next_up: OnceLock<Option<Box<[NextEpisode]>>>,
}

impl Personal {
    pub(crate) fn new(mut rows: Vec<(u32, Arc<PersonalData>)>) -> Self {
        rows.sort_unstable_by_key(|(row, _)| *row);
        Self {
            rows: rows.into(),
            ..Self::default()
        }
    }

    pub(crate) fn rows(&self) -> &[(u32, Arc<PersonalData>)] {
        &self.rows
    }

    /// `None` if the row is as the listing has it.
    pub(crate) fn get(&self, row: usize) -> Option<&PersonalData> {
        let found = self
            .rows
            .binary_search_by_key(&row, |(row, _)| *row as usize);
        found.ok().map(|index| &*self.rows[index].1)
    }

    pub(crate) fn bytes(&self) -> usize {
        const ROW: usize = size_of::<(u32, Arc<PersonalData>)>() + size_of::<PersonalData>();
        size_of::<Self>() + self.rows.len() * ROW
    }
}
