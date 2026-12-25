//! A finished listing: its rows, the index over them and the response they
//! belong to, and what one viewer did with the rows.
use crate::{
    item_list::ItemList,
    page::merge_fields,
    personal::Personal,
    rows::Rows,
    search::{Index, Inventory, Title},
    CatalogError, ItemStore, Pagination, RawPage, SearchRequest, SearchScope, SortPolicy,
};
use jellyswarrm_media::{PersonalData, UserData};
use serde_json::{Map, Value};
use std::sync::Arc;

/// The ordered items of one listing as one viewer gets them. Listings for
/// others ([`Self::for_viewer`]) share everything but what the viewers did.
#[derive(Clone)]
pub struct StoredListing {
    shared: Arc<Shared>,
    personal: Arc<Personal>,
}

/// What does not depend on the viewer.
struct Shared {
    rows: Rows,
    inventory: Option<Inventory>,
    /// `None` for a bare array response.
    envelope: Option<Map<String, Value>>,
}

impl StoredListing {
    /// A listing of `items` in their order. With a scope, and the title of
    /// each item, it can answer other reads.
    pub(crate) fn new(
        items: ItemList,
        index: Option<(SearchScope, &mut dyn ExactSizeIterator<Item = Title>)>,
        envelope: Option<Map<String, Value>>,
    ) -> Self {
        let (scope, titles) = index.unzip();
        let rows = Rows::new(items, titles);
        let inventory = scope.map(|scope| Inventory::new(scope, &rows));
        let shared = Shared {
            rows,
            inventory,
            envelope,
        };
        Self {
            shared: Arc::new(shared),
            personal: Arc::default(),
        }
    }

    pub(crate) fn with_personal(self, rows: Vec<(u32, Arc<PersonalData>)>) -> Self {
        Self {
            personal: Arc::new(Personal::new(rows)),
            ..self
        }
    }

    /// The same listing for a viewer who did this with the items at these rows,
    /// and nothing with the others.
    pub fn for_viewer(&self, rows: impl IntoIterator<Item = (usize, Arc<PersonalData>)>) -> Self {
        let rows = rows
            .into_iter()
            .map(|(row, data)| (crate::rows::row_number(row), data));
        self.clone().with_personal(rows.collect())
    }

    /// The local index over these rows, if the listing can answer other reads.
    pub fn index(&self) -> Option<Index<'_>> {
        let inventory = self.shared.inventory.as_ref()?;
        Some(Index {
            scope: &inventory.scope,
            inventory,
            rows: &self.shared.rows,
            personal: &self.personal,
        })
    }

    pub fn len(&self) -> usize {
        self.shared.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Bytes that this viewer adds. The rest is charged to the store for as
    /// long as somebody's listing is [cached](Self::mark_cached).
    pub fn own_bytes(&self) -> usize {
        size_of::<Self>() + self.personal.bytes()
    }

    /// Bytes the listing would take on its own.
    pub fn standalone_bytes(&self) -> usize {
        self.own_bytes() + self.shared.rows.total_bytes()
    }

    /// Render one page with the same envelope as the stored response.
    pub fn page(&self, pagination: Pagination) -> Value {
        serde_json::from_slice(&self.raw_page(pagination).into_bytes())
            .expect("pages are valid JSON")
    }

    /// [`Self::page`] as JSON text. Records are copied into the page as
    /// stored; only items that the viewer touched are encoded again.
    pub fn raw_page(&self, pagination: Pagination) -> RawPage {
        let start = pagination.start_index.min(self.len());
        let end = pagination.limit.map_or(self.len(), |limit| {
            start.saturating_add(limit).min(self.len())
        });
        self.render(start..end, pagination)
    }

    /// The build already applied this window. Report its original offset
    /// without skipping the first rows a second time.
    pub fn raw_window(&self, pagination: Pagination) -> RawPage {
        self.render(0..self.len(), pagination)
    }

    pub fn by_ids(&self, ids: &[String]) -> Option<RawPage> {
        let index = self.index()?;
        let rows = ids.iter().filter_map(|id| index.position(id));
        Some(self.render(rows, Pagination::unbounded()))
    }

    /// The rows of the requested page in the requested order, and how many rows
    /// match in total. `None` when the listing has no index or lacks what the
    /// request needs. Ask [`SearchRequest::accepts`] first.
    pub fn search_positions(&self, request: &SearchRequest) -> Option<(Vec<usize>, usize)> {
        let pagination = request.page;
        let index = self.index()?;
        let sort = &request.scope.sort;
        if *sort == SortPolicy::Random {
            use rand::seq::SliceRandom;
            let mut order: Vec<_> = (0..self.len() as u32).collect();
            order.shuffle(&mut rand::rng());
            return index.page(request, Some(&order));
        }
        if request.selection.is_some() || sort == &index.scope.sort {
            return index.page(request, None);
        }
        // Playback progress is already indexed. Sorting only the matching
        // items avoids decoding the entire library for Continue Watching.
        if request.is_resume() {
            if sort.is_recently_played() {
                if let Some(order) = index.resume() {
                    return index.page(request, Some(order));
                }
            }
            let (matches, total) = index.window(request, None, Pagination::unbounded())?;
            let rows = self.shared.rows.sorted(sort, &self.personal, matches)?;
            return Some((pagination.apply(rows), total));
        }
        let order = self.shared.rows.order(sort, &self.personal)?;
        index.page(request, Some(&order))
    }

    /// Render rows found by [`Self::search_positions`], without the fields and
    /// images the request did not ask for.
    pub fn render_search_page(
        &self,
        request: &SearchRequest,
        positions: Vec<usize>,
        total: usize,
    ) -> Option<RawPage> {
        let index = self.index()?;
        let mut page = self.render(positions, request.page);
        if request.projects_fields(index.scope) {
            for bytes in &mut page.items {
                let mut value = serde_json::from_slice(bytes).ok()?;
                request.project_item(&mut value, index.scope);
                *bytes = serde_json::to_vec(&value).ok()?;
            }
        }
        page.envelope
            .as_mut()?
            .insert("TotalRecordCount".into(), total.into());
        Some(page)
    }

    fn render(&self, rows: impl IntoIterator<Item = usize>, pagination: Pagination) -> RawPage {
        let rows: Vec<_> = rows.into_iter().collect();
        let items = self.shared.rows.render(&rows).into_iter().zip(rows);
        let items = items.map(|(item, row)| match self.personal.get(row) {
            Some(personal) => with_personal(item, personal),
            None => item,
        });
        let envelope = self.shared.envelope.as_ref().map(|envelope| {
            let mut envelope = envelope.clone();
            envelope.insert(
                "StartIndex".into(),
                serde_json::json!(pagination.start_index.min(i32::MAX as usize)),
            );
            envelope
        });
        RawPage {
            envelope,
            items: items.collect(),
        }
    }

    /// Charge what this listing shares with others to the cache, until
    /// [`Self::unmark_cached`] was called as often.
    pub fn mark_cached(&self) {
        self.shared.rows.mark_cached();
    }

    /// Readers may keep the listing alive; its records then count only as
    /// store bytes.
    pub fn unmark_cached(&self) {
        self.shared.rows.unmark_cached();
    }
}

fn with_personal(item: Vec<u8>, personal: &PersonalData) -> Vec<u8> {
    /// The part of the item's `UserData` that is the same for everybody.
    #[derive(Default, serde::Deserialize)]
    #[serde(default, rename_all = "PascalCase")]
    struct Shown {
        user_data: Keys,
    }
    #[derive(Default, serde::Deserialize)]
    #[serde(default, rename_all = "PascalCase")]
    struct Keys {
        key: Option<String>,
        item_id: Option<String>,
    }
    let keys = serde_json::from_slice::<Shown>(&item).unwrap_or_default();
    let mut user_data = UserData {
        key: keys.user_data.key,
        item_id: keys.user_data.item_id,
        ..UserData::default()
    };
    user_data.put_personal(personal);
    let user_data = serde_json::json!({ "UserData": user_data });
    merge_fields(
        item,
        &serde_json::to_vec(&user_data).expect("JSON values serialize"),
    )
}

/// Building listings from whole responses.
impl ItemStore {
    /// Store a finished response in the order it lists its items: an array of
    /// items, or an object with one under `Items`.
    pub fn store_json(self: &Arc<Self>, response: Value) -> Result<StoredListing, CatalogError> {
        let (items, envelope) = match response {
            Value::Array(items) => (items, None),
            Value::Object(mut envelope) => match envelope.remove("Items") {
                Some(Value::Array(items)) => (items, Some(envelope)),
                _ => {
                    return Err(CatalogError::InvalidListing(
                        "materialized catalog Items must be an array",
                    ))
                }
            },
            _ => {
                return Err(CatalogError::InvalidListing(
                    "invalid materialized catalog envelope",
                ))
            }
        };
        let mut list = ItemList::new(self.clone());
        list.extend_values(items)?;
        Ok(StoredListing::new(list, None, envelope))
    }
}

#[cfg(test)]
mod tests;
