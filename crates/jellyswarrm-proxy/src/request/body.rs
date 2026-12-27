//! What a JSON body names: items, play sessions, and what a playback report plays.
//! None of it is checked against the caller's access here.
use jellyswarrm_media::VirtualItemId;
use serde_json::Value;

use crate::{
    domain::ids::PlaybackSessionId,
    error::ApplicationError,
    protocol::body::{id_field, json_body},
    request::route::{Route, RouteKind},
    translation::json::{walk, ID_FIELDS, MEDIA_ID_LIST_PARENT_FIELDS, SESSION_FIELDS},
};

#[derive(Debug, Default)]
pub(crate) struct BodyClaims {
    pub(crate) media_ids: Vec<VirtualItemId>,
    pub(crate) session_ids: Vec<PlaybackSessionId>,
    pub(crate) report: Option<ReportBody>,
}

/// A playback report. Only these decide its backend, not everything it lists.
#[derive(Debug)]
pub(crate) struct ReportBody {
    pub(crate) item: VirtualItemId,
    pub(crate) source: Option<VirtualItemId>,
    pub(crate) play_session: Option<PlaybackSessionId>,
    /// As the client sent it.
    pub(crate) json: Value,
}

impl BodyClaims {
    /// `None` for a body that is absent, empty or not JSON.
    pub(crate) fn of(
        request: &reqwest::Request,
        route: &Route,
    ) -> Result<Option<Box<Self>>, ApplicationError> {
        let is_report = matches!(route.kind, RouteKind::PlaybackReport(_));
        let Some(mut json) = json_body(request) else {
            return if is_report {
                Err(ApplicationError::InvalidInput(
                    "playback report requires a JSON body",
                ))
            } else {
                Ok(None)
            };
        };
        let mut claims = Self::in_json(&mut json);
        if is_report {
            claims.report = Some(ReportBody::new(json)?);
        }
        Ok(Some(Box::new(claims)))
    }

    pub(crate) fn in_json(json: &mut Value) -> Self {
        let mut claims = Self::default();
        walk(json, |field, value| {
            // Clients may send blank optional IDs instead of omitting them.
            if let Some(id) = value.as_str().filter(|id| !id.trim().is_empty()) {
                if field.is_named(ID_FIELDS) || field.is_item_of(MEDIA_ID_LIST_PARENT_FIELDS) {
                    claims.media_ids.push(id.into());
                } else if field.is_named(SESSION_FIELDS) {
                    claims.session_ids.push(id.into());
                }
            }
            None
        });
        claims
    }
}

impl ReportBody {
    pub(crate) fn new(json: Value) -> Result<Self, ApplicationError> {
        let item = id_field(&json, "ItemId")?;
        let item = item.ok_or(ApplicationError::InvalidInput(
            "playback report requires an item",
        ))?;
        Ok(Self {
            item: item.into(),
            source: id_field(&json, "MediaSourceId")?.map(Into::into),
            play_session: id_field(&json, "PlaySessionId")?.map(Into::into),
            json,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_the_top_level_of_a_report_says_what_it_plays() {
        let nested = json!({"NowPlayingQueue": [{"ItemId": "nested"}]});
        assert!(ReportBody::new(nested).is_err());
        let report = ReportBody::new(json!({
            "ItemId": "item", "Queue": [{"MediaSourceId": "nested", "PlaySessionId": "nested"}],
        }))
        .unwrap();
        assert_eq!(report.item.as_str(), "item");
        assert!(report.source.is_none());
        assert!(report.play_session.is_none());
    }

    #[test]
    fn claims_cover_mixed_case_nested_and_repeated_listed_ids() {
        let claims = BodyClaims::in_json(&mut json!({
            "itemid": "item", "Ids": ["listed", "listed"], "Name": "ignored",
            "Nested": [{"USERID": "user", "playSessionId": "session", "AlbumId": 7}],
        }));
        let mut ids: Vec<_> = claims.media_ids.iter().map(VirtualItemId::as_str).collect();
        ids.sort();
        assert_eq!(ids, ["item", "listed", "listed"]);
        assert_eq!(claims.session_ids.len(), 1);
        assert_eq!(claims.session_ids[0].as_str(), "session");
        assert!(claims.report.is_none());
    }
}
