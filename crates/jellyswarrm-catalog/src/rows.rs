//! The rows of a finished listing and what an index looks up in them. Nothing
//! here depends on the viewer: see [`crate::personal`].
use crate::{
    item_list::{Entry, ItemList, CHUNK},
    personal::Personal,
    search::Title,
    SortPolicy,
};
use jellyswarrm_media::{compare_dates, BaseItemKind, ItemId, MediaItem};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
};

/// Orders kept besides the rows' own, for clients that page through them.
const KEPT_ORDERS: usize = 4;

pub(crate) struct Rows {
    list: ItemList,
    /// By row. Only an indexed listing has them.
    titles: Vec<Arc<Title>>,
    links: Links,
    orders: Orders,
    /// What the rows take besides the records of their items.
    bytes: usize,
    /// Of those records, once somebody asks.
    record_bytes: OnceLock<usize>,
    /// How many listings in the cache show the rows.
    cached: Mutex<usize>,
}

/// How the rows relate to each other.
#[derive(Default)]
struct Links {
    /// All rows, sorted by the ID of their item.
    by_id: Box<[u32]>,
    /// By row: the row of its show or album, or [`NOT_LISTED`].
    parents: Box<[u32]>,
    /// The rows that have a listed parent, sorted by it.
    children: Box<[u32]>,
    /// The kinds of rows that should name their parent but do not.
    unlinked: HashSet<String>,
}

const NOT_LISTED: u32 = u32::MAX;

/// The sorted rows, once somebody sorted them. `None` if that is impossible.
type Order = Arc<OnceLock<Option<Arc<[u32]>>>>;

/// The orders somebody asked for last.
#[derive(Default)]
pub(crate) struct Orders(Mutex<Vec<(SortPolicy, Order)>>);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Orders {
    /// Who asks for the same order meanwhile waits for it.
    fn get(
        &self,
        sort: &SortPolicy,
        rows: impl FnOnce() -> Option<Arc<[u32]>>,
    ) -> Option<Arc<[u32]>> {
        let order = {
            let mut orders = lock(&self.0);
            let known = orders.iter().position(|(other, _)| other == sort);
            let order = match known {
                Some(index) => orders.remove(index).1,
                None => Order::default(),
            };
            if orders.len() == KEPT_ORDERS {
                orders.remove(0);
            }
            orders.push((sort.clone(), Arc::clone(&order)));
            order
        };
        order.get_or_init(rows).clone()
    }
}

impl Links {
    fn new(titles: &[Arc<Title>]) -> Self {
        let rows = 0..row_number(titles.len());
        let mut by_id: Box<[u32]> = rows.clone().collect();
        by_id.sort_unstable_by_key(|row| (titles[*row as usize].id, *row));
        let mut unlinked = HashSet::new();
        let parents: Box<[u32]> = titles
            .iter()
            .map(|title| {
                use BaseItemKind::{Audio, Episode, Season};
                if let Some(link) = &title.link {
                    return find(titles, &by_id, link.parent).unwrap_or(NOT_LISTED);
                }
                if matches!(title.kind, Episode | Season | Audio) {
                    unlinked.insert(title.kind.as_str().to_ascii_lowercase());
                }
                NOT_LISTED
            })
            .collect();
        let parent = |row: &u32| parents[*row as usize];
        let mut children: Box<[u32]> = rows.filter(|row| parent(row) != NOT_LISTED).collect();
        children.sort_unstable_by_key(|row| (parent(row), *row));
        Self {
            by_id,
            parents,
            children,
            unlinked,
        }
    }

    fn bytes(&self) -> usize {
        let rows = [&self.by_id, &self.parents, &self.children];
        rows.map(|rows| size_of_val(&**rows)).iter().sum()
    }
}

/// The last row that shows the item `id`.
fn find(titles: &[Arc<Title>], by_id: &[u32], id: ItemId) -> Option<u32> {
    let shown = |row: &u32| titles[*row as usize].id;
    let end = by_id.partition_point(|row| shown(row) <= id);
    let last = by_id[..end].last()?;
    (shown(last) == id).then_some(*last)
}

pub(crate) fn row_number(row: usize) -> u32 {
    u32::try_from(row).expect("a listing has fewer than u32::MAX rows")
}

impl Rows {
    /// The rows of `list`. An index needs the title of each.
    pub(crate) fn new(
        list: ItemList,
        titles: Option<&mut dyn ExactSizeIterator<Item = Title>>,
    ) -> Self {
        let list = list.shrunk();
        let mut bytes = size_of::<Self>() + list.own_bytes();
        let mut described = Vec::new();
        if let Some(titles) = titles {
            assert_eq!(titles.len(), list.len(), "index and rows must align");
            described.reserve_exact(list.len());
            for entries in list.entries().chunks(CHUNK) {
                let mut records = list.store().write();
                for (entry, title) in entries.iter().zip(&mut *titles) {
                    let (title, more) = records.describe(entry.item, title);
                    described.push(title);
                    bytes += more;
                }
            }
        }
        let links = Links::new(&described);
        let per_row = size_of::<Arc<Title>>() + KEPT_ORDERS * size_of::<u32>();
        bytes += described.len() * per_row + links.bytes();
        Self {
            list,
            titles: described,
            links,
            orders: Orders::default(),
            bytes,
            record_bytes: OnceLock::new(),
            cached: Mutex::default(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.list.len()
    }

    #[cfg(test)]
    pub(crate) fn entries(&self) -> &[Entry] {
        self.list.entries()
    }

    /// The JSON text of the items at `rows`, as nobody touched them.
    pub(crate) fn render(&self, rows: &[usize]) -> Vec<Vec<u8>> {
        let entries: Vec<Entry> = rows.iter().map(|row| self.list.entries()[*row]).collect();
        self.list.store().render(&entries)
    }

    pub(crate) fn title(&self, row: usize) -> &Title {
        &self.titles[row]
    }

    pub(crate) fn position(&self, id: ItemId) -> Option<usize> {
        let row = find(&self.titles, &self.links.by_id, id)?;
        Some(row as usize)
    }

    /// The show or album that the item belongs to.
    pub(crate) fn parent(&self, row: usize) -> Option<usize> {
        let parent = self.links.parents[row];
        (parent != NOT_LISTED).then_some(parent as usize)
    }

    /// The rows that belong to the show or album at `parent`.
    pub(crate) fn children(&self, parent: usize) -> &[u32] {
        let Links {
            parents, children, ..
        } = &self.links;
        let start = children.partition_point(|row| (parents[*row as usize] as usize) < parent);
        let rest = &children[start..];
        let count = rest.partition_point(|row| parents[*row as usize] as usize == parent);
        &rest[..count]
    }

    /// Whether items of this kind do not all name what they belong to.
    pub(crate) fn has_unlinked(&self, kind: &str) -> bool {
        self.links.unlinked.contains(kind)
    }

    /// The rows in the order of `sort`. `None` if an item cannot be read.
    pub(crate) fn order(&self, sort: &SortPolicy, personal: &Personal) -> Option<Arc<[u32]>> {
        let orders = match sort.is_personal() {
            true => &personal.orders,
            false => &self.orders,
        };
        orders.get(sort, || {
            let rows = self.sorted(sort, personal, 0..self.len())?;
            Some(rows.into_iter().map(row_number).collect())
        })
    }

    /// When the last of the played episodes of the show at `row` was played.
    fn last_played(&self, row: usize, personal: &Personal) -> Option<String> {
        let episodes = self.children(row).iter();
        let played = episodes.filter_map(|row| personal.get(*row as usize));
        let dates = played.filter(|data| data.played);
        let dates = dates.filter_map(|data| data.last_played_date.as_deref());
        let last = dates.max_by(|one, other| compare_dates(Some(one), Some(other)));
        last.map(str::to_owned)
    }

    /// `rows` in the order of `sort`. `None` if an item cannot be read.
    pub(crate) fn sorted(
        &self,
        sort: &SortPolicy,
        personal: &Personal,
        rows: impl IntoIterator<Item = usize>,
    ) -> Option<Vec<usize>> {
        let shows = match sort {
            SortPolicy::ShowsPlayed(order) => Some(SortPolicy::by_date_played(*order)),
            _ => None,
        };
        let sort = shows.as_ref().unwrap_or(sort);
        let mut rows = rows.into_iter();
        let mut keys = Vec::new();
        loop {
            let chunk: Vec<_> = rows.by_ref().take(CHUNK).collect();
            if chunk.is_empty() {
                break;
            }
            // Labels change no order.
            let entries = chunk.iter().map(|row| Entry {
                overlay: None,
                ..self.list.entries()[*row]
            });
            let items = self.list.store().render(&entries.collect::<Vec<_>>());
            for (row, item) in chunk.into_iter().zip(items) {
                let mut item: MediaItem = serde_json::from_slice(&item).ok()?;
                if let (Some(data), Some(personal)) = (&mut item.user_data, personal.get(row)) {
                    data.put_personal(personal);
                }
                if shows.is_some() {
                    let data = item.user_data.get_or_insert_default();
                    data.last_played_date = self.last_played(row, personal);
                }
                keys.push((row, sort.key(&item)));
            }
        }
        sort.sort_compact(&mut keys);
        Some(keys.into_iter().map(|(row, _)| row).collect())
    }

    /// Bytes of the rows, including the records only they keep.
    pub(crate) fn total_bytes(&self) -> usize {
        let records = self.record_bytes.get_or_init(|| self.list.unpinned_bytes());
        self.bytes + records
    }

    /// Charge the rows to the cache for as long as it holds any listing of them.
    pub(crate) fn mark_cached(&self) {
        let mut cached = lock(&self.cached);
        *cached += 1;
        if *cached == 1 {
            self.list.mark_cached();
            self.list.store().write().cached_bytes += self.bytes;
        }
    }

    pub(crate) fn unmark_cached(&self) {
        let mut cached = lock(&self.cached);
        *cached = cached.checked_sub(1).expect("the listing was cached");
        if *cached == 0 {
            self.uncharge();
        }
    }

    fn uncharge(&self) {
        self.list.unmark_cached();
        self.list.store().write().cached_bytes -= self.bytes;
    }
}

impl Drop for Rows {
    fn drop(&mut self) {
        if *lock(&self.cached) > 0 {
            self.uncharge();
        }
    }
}
