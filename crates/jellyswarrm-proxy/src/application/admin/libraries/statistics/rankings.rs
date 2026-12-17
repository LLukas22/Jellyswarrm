//! Rank the last successful inventories. Multiple editions on one host count once.
use crate::media::{
    grouping::MediaDedupPlan,
    identity::{MediaAlias, MediaKind},
};
use jellyfin_api::models::BaseItem;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Formats {
    pub(super) hd: bool,
    pub(super) uhd: bool,
    pub(super) hdr: bool,
}

impl Formats {
    pub(super) fn from_item(item: &BaseItem) -> Self {
        let mut formats = Self::default();
        let sources = item.extra.get("MediaSources").and_then(Value::as_array);
        for source in sources.into_iter().flatten() {
            let streams = source["MediaStreams"].as_array();
            for stream in streams.into_iter().flatten() {
                formats.observe(stream);
            }
        }
        formats
    }

    fn observe(&mut self, stream: &Value) {
        if stream["Type"] != "Video" {
            return;
        }
        let width = stream["Width"].as_u64().unwrap_or_default();
        let height = stream["Height"].as_u64().unwrap_or_default();
        if width >= 3840 || height >= 2160 {
            self.uhd = true;
        } else if width >= 1280 || height >= 720 {
            self.hd = true;
        }
        let range = stream["VideoRangeType"].as_str().unwrap_or_default();
        self.hdr |= stream["VideoRange"] == "HDR"
            || range.starts_with("HDR")
            || range.starts_with("DOVI")
            || range == "HLG";
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Title {
    name: String,
    year: Option<i32>,
    series: bool,
    pub(super) provider_ids: Option<Value>,
}

impl Title {
    /// `None` unless `kind` is a movie or series.
    pub(super) fn new(
        kind: &str,
        name: &str,
        year: Option<i32>,
        provider_ids: Option<Value>,
    ) -> Option<Self> {
        let series = match kind {
            "Movie" => false,
            "Series" => true,
            _ => return None,
        };
        Some(Self {
            name: name.to_owned(),
            year,
            series,
            provider_ids,
        })
    }
}

/// One copy of a title on a host.
pub(crate) struct HostedTitle {
    pub(super) host: i64,
    pub(super) item_id: String,
    pub(super) title: Title,
    /// `None` until a scan has read the copy.
    pub(super) formats: Option<Formats>,
}

pub(crate) struct RankedTitle {
    pub(crate) series: bool,
    /// Distinct hosts carrying the title.
    pub(crate) hosts: Vec<i64>,
    /// Every lowercase name the hosts use, one per line, the displayed one first.
    pub(crate) search_names: String,
    pub(crate) name: String,
    pub(crate) year: Option<i32>,
    /// Hosts whose copy was scanned, which the format counts cover.
    pub(crate) scanned: usize,
    pub(crate) hd: usize,
    pub(crate) uhd: usize,
    pub(crate) hdr: usize,
}

#[derive(Default)]
pub(crate) struct Rankings {
    pub(crate) titles: Vec<RankedTitle>,
}

impl Rankings {
    pub(crate) fn from_catalog(catalog: Vec<HostedTitle>) -> Self {
        let entries = catalog.into_iter().map(|copy| {
            let title = &copy.title;
            let kind = if title.series {
                MediaKind::Series
            } else {
                MediaKind::Movie
            };
            let aliases = MediaAlias::from_provider_ids(kind, title.provider_ids.as_ref(), "");
            let fallback = if !aliases.is_empty() {
                String::new()
            } else if let Some(year) = title.year.filter(|_| !title.name.trim().is_empty()) {
                format!(
                    "{}:{year}:{}",
                    kind.as_str(),
                    title.name.trim().to_lowercase()
                )
            } else {
                format!("item:{}:{}", copy.host, copy.item_id)
            };
            (copy, aliases, fallback)
        });
        let mut rankings = Self::default();
        for mut group in MediaDedupPlan::group(entries, false).into_groups() {
            let title = &group.members[0].title;
            let mut row = RankedTitle {
                series: title.series,
                hosts: Vec::new(),
                search_names: title.name.to_lowercase(),
                name: title.name.clone(),
                year: title.year,
                scanned: 0,
                hd: 0,
                uhd: 0,
                hdr: 0,
            };
            for copy in &group.members[1..] {
                let name = copy.title.name.to_lowercase();
                if !row.search_names.lines().any(|known| known == name) {
                    row.search_names.push('\n');
                    row.search_names.push_str(&name);
                }
            }
            group.members.sort_unstable_by_key(|copy| copy.host);
            for editions in group.members.chunk_by(|a, b| a.host == b.host) {
                let formats = || editions.iter().filter_map(|copy| copy.formats);
                row.hosts.push(editions[0].host);
                row.scanned += usize::from(formats().next().is_some());
                row.hd += usize::from(formats().any(|formats| formats.hd));
                row.uhd += usize::from(formats().any(|formats| formats.uhd));
                row.hdr += usize::from(formats().any(|formats| formats.hdr));
            }
            rankings.titles.push(row);
        }
        rankings.titles.sort_by(|a, b| {
            b.hosts
                .len()
                .cmp(&a.hosts.len())
                .then_with(|| a.search_names.cmp(&b.search_names))
                .then_with(|| a.year.cmp(&b.year))
                .then_with(|| a.series.cmp(&b.series))
        });
        rankings
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn title(host: i64, kind: &str, name: &str, ids: Value, width: u32) -> HostedTitle {
        let item = serde_json::from_value(json!({
            "Type":kind,"Name":name,"Id":name,
            "MediaSources":[{"MediaStreams":[{"Type":"Video","Width":width,"VideoRange": if width == 3840 {"HDR"} else {"SDR"}}]}]
        })).unwrap();
        HostedTitle {
            host,
            item_id: name.into(),
            title: Title::new(kind, name, Some(1984), Some(ids)).unwrap(),
            formats: (width > 0).then(|| Formats::from_item(&item)),
        }
    }

    #[test]
    fn ranks_distinct_hosts_across_editions_formats_and_provider_aliases() {
        let tmdb = || json!({"Tmdb":"218"});
        let both = json!({"Tmdb":"218","Imdb":"tt0088247"});
        let mut catalog = vec![
            title(1, "Movie", "The Terminator", tmdb(), 1920),
            title(1, "Movie", "The Terminator", tmdb(), 3840),
            title(2, "Movie", "Terminator", json!({"Imdb":"tt0088247"}), 3840),
            title(3, "Movie", "The Terminator", both, 0),
            title(1, "Series", "Different series", tmdb(), 0),
        ];
        for i in (0..15).rev() {
            catalog.push(title(1, "Movie", &format!("Film {i:02}"), json!({}), 0));
        }
        let ranks = Rankings::from_catalog(catalog);
        assert_eq!(ranks.titles.len(), 17);
        let top = &ranks.titles[0];
        assert_eq!(top.name, "The Terminator");
        assert_eq!((top.hosts.len(), top.hd, top.uhd, top.hdr), (3, 1, 2, 2));
        assert_eq!(top.scanned, 2);
        assert!(top.search_names.lines().any(|name| name == "terminator"));
        assert_eq!(ranks.titles.last().unwrap().name, "Film 14");
        assert_eq!(ranks.titles.iter().find(|t| t.series).unwrap().hosts, [1]);
    }

    #[test]
    fn unidentified_remakes_stay_separate() {
        let mut remake = title(3, "Movie", "Example", json!({}), 0);
        remake.title.year = Some(2020);
        let ranks = Rankings::from_catalog(vec![
            title(1, "Movie", "Example", json!({}), 0),
            title(2, "Movie", "example", json!({}), 0),
            remake,
        ]);
        assert_eq!(
            ranks
                .titles
                .iter()
                .map(|t| t.hosts.len())
                .collect::<Vec<_>>(),
            [2, 1]
        );
    }
}
