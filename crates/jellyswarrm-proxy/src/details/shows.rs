//! What a merged show, season or album is to the viewer. No single copy can tell:
//! each server only counts the episodes it has itself.
use std::{collections::HashMap, time::Duration};

use futures_util::future::join_all;
use jellyswarrm_index::{Contents, Counts};
use jellyswarrm_media::{ItemId, MediaItem, Playback, UserData, VirtualItemId};

use crate::{
    media::storage::MappedMember, request::ClientRequest, servers::Server, services::Services,
};

/// Wait this long for the index before showing what the preferred copy says.
const WITHIN: Duration = Duration::from_secs(2);

/// Complete `item`, which is one of `copies`, with what the index knows of all.
pub(crate) async fn complete_folder(
    state: &Services,
    request: &ClientRequest,
    copies: &[MappedMember],
    item: &mut MediaItem,
) {
    if copies.len() < 2 {
        return;
    }
    let held = copies.iter().map(|copy| async move {
        let target = request.context.target(copy.server.id).ok()?;
        let indexer = &state.indexer;
        let account = indexer.account(target.session()?, &copy.server, false)?;
        let id = copy.mapping.original_media_id.as_str();
        account.held(state, id).await
    });
    let Ok(held) = tokio::time::timeout(WITHIN, join_all(held)).await else {
        return;
    };
    let states = held.iter().flatten().filter_map(|held| held.state.as_ref());
    if let Some(data) = &mut item.user_data {
        for state in states {
            data.add_preferences(&UserData::from(&**state));
        }
    }
    let contents = held.iter().map(|held| held.as_ref()?.contents.as_ref());
    if let Some(contents) = contents.collect::<Option<Vec<_>>>() {
        Counts::of(contents).apply(item);
    }
}

/// What `server` has of the `seasons` of one show, by the number that each has
/// there. Those that the index does not know are left out.
pub(crate) async fn season_contents(
    state: &Services,
    request: &ClientRequest,
    server: &Server,
    seasons: Vec<(usize, VirtualItemId)>,
) -> HashMap<usize, Contents> {
    let contents = async {
        let target = request.context.target(server.id).ok()?;
        let account = state.indexer.account(target.session()?, server, false)?;
        let mut held = Vec::with_capacity(seasons.len());
        for (number, id) in &seasons {
            let item = state.media_storage.item(id).await.ok()??;
            let id = item.mapping.original_media_id.as_str();
            held.push((ItemId::new(id), *number));
        }
        account.contents(state, held).await
    };
    let contents = tokio::time::timeout(WITHIN, contents).await;
    contents.ok().flatten().unwrap_or_default()
}
