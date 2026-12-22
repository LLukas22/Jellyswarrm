//! Combine the items of several servers into one ordered client response.
use crate::application::error::ApplicationError;
use crate::servers::storage::Server;
use jellyswarrm_catalog::{CatalogItem, ResponseShape};
use jellyswarrm_media::ItemsResponseVariants;
#[cfg(test)]
use jellyswarrm_media::MediaItem;
use std::collections::VecDeque;

pub(crate) struct ServerItems {
    pub(crate) response: ItemsResponseVariants,
    pub(crate) server: Server,
}

#[derive(Default)]
pub(crate) struct FederatedItems {
    items: Vec<CatalogItem>,
}

impl FederatedItems {
    #[cfg(test)]
    pub(super) fn new(items: Vec<MediaItem>) -> Self {
        Self {
            items: items.into_iter().map(Into::into).collect(),
        }
    }

    #[cfg(test)]
    pub(super) fn interleaved(responses: Vec<ItemsResponseVariants>) -> Self {
        Self::new(interleave(responses))
    }

    pub(crate) fn from_merged_items(items: Vec<CatalogItem>) -> Self {
        Self { items }
    }

    pub(super) fn merge_interleaved(mut self, server_items: Vec<Vec<CatalogItem>>) -> Self {
        self.items.extend(interleave_catalog(server_items));
        self
    }

    #[cfg(test)]
    pub(crate) fn into_response(
        self,
        url: &url::Url,
        shape: ResponseShape,
    ) -> ItemsResponseVariants {
        self.into_response_with_policy(
            &super::request_policy::CatalogRequestPolicy::from_url(url),
            shape,
        )
    }

    /// Render the client's page.
    pub(super) fn into_json(
        self,
        policy: &super::request_policy::CatalogRequestPolicy,
        shape: ResponseShape,
    ) -> Result<serde_json::Value, ApplicationError> {
        serde_json::to_value(self.into_response_with_policy(policy, shape))
            .map_err(ApplicationError::Serialization)
    }

    pub(super) fn into_response_with_policy(
        mut self,
        policy: &super::request_policy::CatalogRequestPolicy,
        shape: ResponseShape,
    ) -> ItemsResponseVariants {
        policy.sort.apply(&mut self.items);
        if let Some(start_id) = &policy.episode_start_id {
            let start = self.items.iter().position(|item| &item.id == start_id);
            self.items.drain(..start.unwrap_or(self.items.len()));
        }
        let total_count = self.items.len();
        let items = policy
            .pagination
            .apply(self.items)
            .into_iter()
            .map(CatalogItem::present)
            .collect();
        shape.wrap(items, total_count, policy.pagination)
    }
}

#[cfg(test)]
fn interleave(responses: Vec<ItemsResponseVariants>) -> Vec<MediaItem> {
    interleave_catalog(
        responses
            .into_iter()
            .map(|response| response.into_items().into_iter().map(Into::into).collect())
            .collect(),
    )
    .into_iter()
    .map(|entry| entry.item)
    .collect()
}

fn interleave_catalog(responses: Vec<Vec<CatalogItem>>) -> Vec<CatalogItem> {
    interleave_sources(responses, |item| item.is_live_tv_user_view())
}

pub(super) fn interleave_sources<T>(
    responses: Vec<Vec<T>>,
    is_live_tv_view: impl Fn(&T) -> bool,
) -> Vec<T> {
    let mut queues = responses
        .into_iter()
        .map(VecDeque::from)
        .collect::<Vec<_>>();
    let mut remaining = queues.iter().map(VecDeque::len).sum();
    let mut items = Vec::with_capacity(remaining);
    let mut has_live_tv_user_view = false;

    while remaining > 0 {
        for queue in &mut queues {
            let Some(item) = queue.pop_front() else {
                continue;
            };
            remaining -= 1;

            if is_live_tv_view(&item) {
                if has_live_tv_user_view {
                    continue;
                }
                has_live_tv_user_view = true;
            }

            items.push(item);
        }
    }

    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn episode_window_is_inclusive_sorted_and_never_restarts_at_an_unrelated_episode() {
        for (anchor, expected, total) in [
            ("first", vec!["second"], 3),
            ("second", vec!["third"], 2),
            ("third", vec![], 1),
            ("missing", vec![], 0),
        ] {
            let url = url::Url::parse(&format!(
                "http://localhost/Shows/show/Episodes?StartItemId={anchor}&StartIndex=1&Limit=1"
            ))
            .unwrap();
            let items = [("third", 2, 1), ("first", 1, 1), ("second", 1, 2)]
                .into_iter()
                .map(|(id, season, episode)| {
                    serde_json::from_value(json!({
                        "Id": id, "Type": "Episode", "ParentIndexNumber": season, "IndexNumber": episode
                    }))
                    .unwrap()
                })
                .collect();
            let ItemsResponseVariants::WithCount(result) =
                FederatedItems::new(items).into_response(&url, ResponseShape::Counted)
            else {
                panic!("expected counted response")
            };
            assert_eq!(item_ids(&result.items), expected);
            assert_eq!(result.total_record_count, total);
            assert_eq!(result.start_index, 1);
        }
    }

    #[test]
    fn shared_request_policy_survives_upstream_pagination_rewrites() {
        use super::super::request_policy::{set_upstream_page, CatalogRequestPolicy};
        let mut url = url::Url::parse(
            "http://localhost/Items?StartIndex=1&Limit=1&SortBy=DateCreated&SortOrder=Descending",
        )
        .unwrap();
        let policy = CatalogRequestPolicy::from_url(&url);
        policy.prepare_upstream(&mut url, true);
        assert!(url.query_pairs().any(|(key, fields)| key == "Fields"
            && fields.contains("DateCreated")
            && fields.contains("ProviderIds")));
        set_upstream_page(&mut url, 0, 100);
        let items = [
            ("old", "2020-01-01T00:00:00Z"),
            ("new", "2022-01-01T00:00:00Z"),
            ("middle", "2021-01-01T00:00:00Z"),
        ]
        .into_iter()
        .map(|(id, date)| {
            serde_json::from_value(json!({"Id": id, "Type": "Movie", "DateCreated": date})).unwrap()
        })
        .collect();
        let ItemsResponseVariants::WithCount(result) =
            FederatedItems::new(items).into_response_with_policy(&policy, ResponseShape::Counted)
        else {
            panic!("expected counted response");
        };
        assert_eq!(result.start_index, 1);
        assert_eq!(result.total_record_count, 3);
        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].id, "middle");
    }

    #[test]
    fn next_up_preserves_interleaved_ranks_before_pagination() {
        let url = url::Url::parse("http://localhost/Shows/NextUp?StartIndex=1&Limit=3").unwrap();
        let response = FederatedItems::interleaved(vec![
            ItemsResponseVariants::Bare(vec![
                named_media_item("a1", "Zulu"),
                named_media_item("a2", "Alpha"),
            ]),
            ItemsResponseVariants::Bare(vec![
                named_media_item("b1", "Yankee"),
                named_media_item("b2", "Beta"),
                named_media_item("b3", "Charlie"),
            ]),
        ])
        .into_response(&url, ResponseShape::Counted);

        let ItemsResponseVariants::WithCount(response) = response else {
            panic!("expected counted response");
        };
        assert_eq!(item_ids(&response.items), vec!["b1", "a2", "b2"]);
        assert_eq!(response.total_record_count, 5);
        assert_eq!(response.start_index, 1);
    }

    #[test]
    fn show_children_sort_numerically_before_pagination() {
        for (endpoint, kind, numbers, expected) in [
            (
                "Seasons",
                "Season",
                vec![(0, 10), (0, 2), (0, 1)],
                vec!["2", "10"],
            ),
            (
                "Episodes",
                "Episode",
                vec![(2, 1), (1, 10), (1, 2)],
                vec!["10", "1"],
            ),
        ] {
            let items = numbers
                .into_iter()
                .map(|(season, index)| {
                    serde_json::from_value(json!({
                        "Id": index.to_string(), "Type": kind,
                        "Name": format!("Title {index}"),
                        "ParentIndexNumber": season, "IndexNumber": index,
                    }))
                    .unwrap()
                })
                .collect();
            let url = url::Url::parse(&format!(
                "http://localhost/Shows/show/{endpoint}?StartIndex=1&Limit=2"
            ))
            .unwrap();
            let response = FederatedItems::new(items).into_response(&url, ResponseShape::Counted);
            let ItemsResponseVariants::WithCount(response) = response else {
                panic!("expected count")
            };
            assert_eq!(item_ids(&response.items), expected);
            assert_eq!(response.total_record_count, 3);
            assert_eq!(response.start_index, 1);
        }
    }

    #[test]
    fn show_children_numeric_ties_paginate_by_id_regardless_of_input_order() {
        for (endpoint, kind) in [("Seasons", "Season"), ("Episodes", "Episode")] {
            let url = url::Url::parse(&format!(
                "http://localhost/Shows/show/{endpoint}?StartIndex=1&Limit=1"
            ))
            .unwrap();
            for ids in [["a", "b", "c"], ["c", "a", "b"]] {
                let items = ids
                    .into_iter()
                    .map(|id| {
                        serde_json::from_value(json!({
                            "Id": id, "Type": kind,
                            "ParentIndexNumber": 1, "IndexNumber": 2,
                        }))
                        .unwrap()
                    })
                    .collect();
                let response = FederatedItems::new(items).into_response(&url, ResponseShape::Bare);
                assert_eq!(item_ids(&response.into_items()), vec!["b"]);
            }
        }
    }

    #[test]
    fn pagination_slices_after_interleave() {
        let url = url::Url::parse("http://localhost/Shows/NextUp?StartIndex=1&Limit=2").unwrap();
        let response = FederatedItems::interleaved(vec![
            ItemsResponseVariants::Bare(vec![media_item("a1", None), media_item("a2", None)]),
            ItemsResponseVariants::Bare(vec![media_item("b1", None), media_item("b2", None)]),
        ])
        .into_response(&url, ResponseShape::Bare);

        assert_eq!(item_ids(&response.into_items()), vec!["b1", "a2"]);
    }

    #[test]
    fn interleave_round_robins_uneven_server_lists() {
        let items = FederatedItems::interleaved(vec![
            ItemsResponseVariants::Bare(vec![media_item("a1", None), media_item("a2", None)]),
            ItemsResponseVariants::Bare(vec![
                media_item("b1", None),
                media_item("b2", None),
                media_item("b3", None),
            ]),
            ItemsResponseVariants::Bare(vec![media_item("c1", None)]),
        ]);

        assert_eq!(
            items
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a1", "b1", "c1", "a2", "b2", "b3"]
        );
    }

    #[test]
    fn interleave_keeps_only_one_live_tv_user_view() {
        let items = FederatedItems::interleaved(vec![
            ItemsResponseVariants::Bare(vec![
                media_item("live-one", Some("livetv")),
                media_item("movie-one", None),
            ]),
            ItemsResponseVariants::Bare(vec![
                media_item("live-two", Some("livetv")),
                media_item("movie-two", None),
            ]),
        ]);

        assert_eq!(
            items
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["live-one", "movie-one", "movie-two"]
        );
    }

    #[test]
    fn interleave_does_not_dedupe_non_user_view_live_tv_items() {
        let items = FederatedItems::interleaved(vec![
            ItemsResponseVariants::Bare(vec![typed_media_item(
                "channel-one",
                "LiveTvChannel",
                Some("livetv"),
            )]),
            ItemsResponseVariants::Bare(vec![typed_media_item(
                "channel-two",
                "LiveTvChannel",
                Some("livetv"),
            )]),
        ]);

        assert_eq!(
            items
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["channel-one", "channel-two"]
        );
    }

    #[test]
    fn pipeline_sorts_then_paginates_with_exact_total() {
        let url =
            url::Url::parse("http://localhost/Items?SortBy=SortName&StartIndex=1&Limit=1").unwrap();
        let response = FederatedItems::new(vec![
            named_media_item("c", "Charlie"),
            named_media_item("a", "Alpha"),
            named_media_item("b", "Beta"),
        ])
        .into_response(&url, ResponseShape::Counted);

        let ItemsResponseVariants::WithCount(response) = response else {
            panic!("expected counted response");
        };
        assert_eq!(
            (
                item_ids(&response.items),
                response.total_record_count,
                response.start_index,
            ),
            (vec!["b"], 3, 1)
        );
    }

    fn item_ids(items: &[MediaItem]) -> Vec<&str> {
        items.iter().map(|item| item.id.as_str()).collect()
    }

    fn media_item(id: &str, collection_type: Option<&str>) -> MediaItem {
        typed_media_item(id, "UserView", collection_type)
    }

    fn named_media_item(id: &str, name: &str) -> MediaItem {
        serde_json::from_value(json!({
            "Id": id,
            "Name": name,
            "SortName": name,
            "Type": "Movie",
        }))
        .unwrap()
    }

    fn typed_media_item(id: &str, item_type: &str, collection_type: Option<&str>) -> MediaItem {
        let mut item = json!({
            "Id": id,
            "Type": item_type,
        });
        if let Some(collection_type) = collection_type {
            item["CollectionType"] = json!(collection_type);
        }
        serde_json::from_value(item).unwrap()
    }
}
