//! Find the IDs and playback hints a client's JSON body claims. Reads only the
//! document: owners, sessions and access are resolved by `application::request`.
use anyhow::Result;
use serde_json::Value;

use super::{
    field_matcher::{ID_FIELDS, MEDIA_ID_LIST_PARENT_FIELDS, SESSION_FIELDS, USER_FIELDS},
    json_processor::{walk, Field},
};
use crate::{domain::ids::PlaybackSessionId, protocol::routes::PlaybackSessionAction};
use jellyswarrm_media::VirtualItemId;

/// Client-supplied identities. None of them establishes ownership or access.
#[derive(Debug, Default)]
pub(crate) struct BodyClaims {
    pub(crate) found_ids: Vec<String>,
    pub(crate) found_session_ids: Vec<String>,
    pub(crate) found_user_ids: Vec<String>,
    /// Top-level fields of a playback report.
    pub(crate) requested_play_session_id: Option<PlaybackSessionId>,
    pub(crate) requested_play_item_id: Option<VirtualItemId>,
    pub(crate) requested_play_source_id: Option<VirtualItemId>,
}

pub(crate) fn body_claims(
    json: &mut Value,
    playback_session_action: Option<PlaybackSessionAction>,
) -> Result<BodyClaims> {
    let mut claims = BodyClaims::default();
    walk(json, |field, value| {
        if playback_session_action.is_some() && field.is_top_level() {
            claims.record_playback(field, value)?;
        }
        // Clients may send blank optional IDs instead of omitting them.
        let Some(id) = value.as_str().filter(|id| !id.trim().is_empty()) else {
            return Ok(None);
        };
        if field.is_named(ID_FIELDS) || field.is_item_of(MEDIA_ID_LIST_PARENT_FIELDS) {
            claims.found_ids.push(id.to_owned());
        } else if field.is_named(SESSION_FIELDS) {
            claims.found_session_ids.push(id.to_owned());
        } else if field.is_named(USER_FIELDS) {
            claims.found_user_ids.push(id.to_owned());
        }
        Ok(None)
    })?;
    Ok(claims)
}

impl BodyClaims {
    fn record_playback(&mut self, field: &Field<'_>, value: &Value) -> Result<()> {
        let is_item = field.is_named(&["ItemId"]);
        if value.is_null() || !(is_item || field.is_named(&["MediaSourceId", "PlaySessionId"])) {
            return Ok(());
        }
        let id = value
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("invalid playback authority field"))?;
        if id.trim().is_empty() {
            anyhow::ensure!(!is_item, "playback report requires a nonempty item ID");
            return Ok(());
        }
        if is_item {
            record_authority(&mut self.requested_play_item_id, id)
        } else if field.is_named(&["MediaSourceId"]) {
            record_authority(&mut self.requested_play_source_id, id)
        } else {
            record_authority(&mut self.requested_play_session_id, id)
        }
    }
}

/// A report may repeat an authority field only with the same identity.
fn record_authority<T>(field: &mut Option<T>, id: &str) -> Result<()>
where
    T: PartialEq + for<'a> From<&'a str>,
{
    let id = T::from(id);
    if field.as_ref().is_some_and(|previous| *previous != id) {
        anyhow::bail!("conflicting playback authority fields");
    }
    *field = Some(id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn array_object_fields_cannot_claim_top_level_playback_authority() {
        let claims = body_claims(
            &mut json!([{"ItemId":"nested-item", "MediaSourceId":"nested-source", "PlaySessionId":"nested-session"}]),
            Some(PlaybackSessionAction::Refresh),
        )
        .unwrap();
        assert!(claims.requested_play_item_id.is_none());
        assert!(claims.requested_play_source_id.is_none());
        assert!(claims.requested_play_session_id.is_none());
    }

    #[test]
    fn claims_cover_mixed_case_nested_and_repeated_listed_ids() {
        let mut body = json!({
            "itemid": "item", "Ids": ["listed", "listed"], "Name": "ignored",
            "Nested": [{"USERID": "user", "playSessionId": "session", "AlbumId": 7}],
        });
        let claims = body_claims(&mut body, None).unwrap();
        let mut ids = claims.found_ids.clone();
        ids.sort();
        assert_eq!(ids, ["item", "listed", "listed"]);
        assert_eq!(claims.found_user_ids, ["user"]);
        assert_eq!(claims.found_session_ids, ["session"]);
        assert!(
            claims.requested_play_item_id.is_none(),
            "only reports carry playback authority"
        );
    }
}
