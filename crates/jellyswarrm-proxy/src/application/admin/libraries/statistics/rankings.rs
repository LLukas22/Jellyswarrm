//! Rank the last successful inventories. Multiple editions on one host count once.
use crate::media::{
    grouping::MediaDedupPlan,
    identity::{MediaAlias, MediaKind},
};
use jellyfin_api::models::BaseItem;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Default, Serialize, Deserialize)]
struct Formats {
    hd: bool,
    uhd: bool,
    hdr: bool,
}

impl Formats {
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

#[derive(Serialize, Deserialize)]
pub(crate) struct Title {
    name: String,
    year: Option<i32>,
    series: bool,
    item_id: String,
    provider_ids: Option<Value>,
    formats: Formats,
}

impl Title {
    pub(crate) fn from_item(item: &BaseItem) -> Option<Self> {
        let series = match item.type_.as_str() {
            "Movie" => false,
            "Series" => true,
            _ => return None,
        };
        let mut formats = Formats::default();
        if !series {
            let sources = item
                .extra
                .get("MediaSources")
                .and_then(Value::as_array)
                .into_iter()
                .flatten();
            for streams in sources
                .filter_map(|s| s.get("MediaStreams"))
                .chain(item.extra.get("MediaStreams"))
            {
                for stream in streams.as_array().into_iter().flatten() {
                    formats.observe(stream);
                }
            }
        }
        Some(Self {
            name: item.name.clone(),
            year: item.production_year,
            series,
            item_id: item.id.clone(),
            provider_ids: item.extra.get("ProviderIds").cloned(),
            formats,
        })
    }
}

pub(crate) struct RankedTitle {
    pub(crate) series: bool,
    /// Distinct hosts carrying the title.
    pub(crate) hosts: Vec<i64>,
    /// Every lowercase name the hosts use, one per line, the displayed one first.
    pub(crate) search_names: String,
    pub(crate) name: String,
    pub(crate) year: Option<i32>,
    pub(crate) hd: usize,
    pub(crate) uhd: usize,
    pub(crate) hdr: usize,
}

#[derive(Default)]
pub(crate) struct Rankings {
    pub(crate) titles: Vec<RankedTitle>,
}

impl Rankings {
    pub(crate) fn from_catalog(catalog: Vec<(i64, Title)>) -> Self {
        let entries = catalog.into_iter().map(|(host, title)| {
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
                format!("item:{host}:{}", title.item_id)
            };
            ((host, title), aliases, fallback)
        });
        let mut rankings = Self::default();
        for mut group in MediaDedupPlan::group(entries, false).into_groups() {
            let title = &group.members[0].1;
            let mut row = RankedTitle {
                series: title.series,
                hosts: Vec::new(),
                search_names: title.name.to_lowercase(),
                name: title.name.clone(),
                year: title.year,
                hd: 0,
                uhd: 0,
                hdr: 0,
            };
            for (_, title) in &group.members[1..] {
                let name = title.name.to_lowercase();
                if !row.search_names.lines().any(|known| known == name) {
                    row.search_names.push('\n');
                    row.search_names.push_str(&name);
                }
            }
            group.members.sort_unstable_by_key(|(host, _)| *host);
            for editions in group.members.chunk_by(|a, b| a.0 == b.0) {
                row.hosts.push(editions[0].0);
                row.hd += usize::from(editions.iter().any(|(_, title)| title.formats.hd));
                row.uhd += usize::from(editions.iter().any(|(_, title)| title.formats.uhd));
                row.hdr += usize::from(editions.iter().any(|(_, title)| title.formats.hdr));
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

    fn title(kind: &str, name: &str, ids: Value, width: u32) -> Title {
        let item = serde_json::from_value(json!({
            "Type":kind,"Name":name,"ProductionYear":1984,"Id":name,"ProviderIds":ids,
            "MediaSources":[{"MediaStreams":[{"Type":"Video","Width":width,"VideoRange": if width == 3840 {"HDR"} else {"SDR"}}]}]
        })).unwrap();
        Title::from_item(&item).unwrap()
    }

    #[test]
    fn ranks_distinct_hosts_across_editions_formats_and_provider_aliases() {
        let mut catalog = vec![
            (
                1,
                title("Movie", "The Terminator", json!({"Tmdb":"218"}), 1920),
            ),
            (
                1,
                title("Movie", "The Terminator", json!({"Tmdb":"218"}), 3840),
            ),
            (
                2,
                title("Movie", "Terminator", json!({"Imdb":"tt0088247"}), 3840),
            ),
            (
                3,
                title(
                    "Movie",
                    "The Terminator",
                    json!({"Tmdb":"218","Imdb":"tt0088247"}),
                    0,
                ),
            ),
            (
                1,
                title("Series", "Different series", json!({"Tmdb":"218"}), 0),
            ),
        ];
        for i in (0..15).rev() {
            catalog.push((1, title("Movie", &format!("Film {i:02}"), json!({}), 0)));
        }
        let ranks = Rankings::from_catalog(catalog);
        assert_eq!(ranks.titles.len(), 17);
        let top = &ranks.titles[0];
        assert_eq!(top.name, "The Terminator");
        assert_eq!((top.hosts.len(), top.hd, top.uhd, top.hdr), (3, 1, 2, 2));
        assert!(top.search_names.lines().any(|name| name == "terminator"));
        assert_eq!(ranks.titles.last().unwrap().name, "Film 14");
        assert_eq!(ranks.titles.iter().find(|t| t.series).unwrap().hosts, [1]);
    }

    #[test]
    fn unidentified_remakes_stay_separate() {
        let mut remake = title("Movie", "Example", json!({}), 0);
        remake.year = Some(2020);
        let ranks = Rankings::from_catalog(vec![
            (1, title("Movie", "Example", json!({}), 0)),
            (2, title("Movie", "example", json!({}), 0)),
            (3, remake),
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
