//! What a merged show, season or album is to the viewer. No single copy can tell:
//! each server only counts the episodes it has itself.
use std::{collections::HashMap, hash::Hash, time::Duration};

use futures_util::future::join_all;
use jellyswarrm_index::{Contents, Counts};
use jellyswarrm_media::{ItemId, MediaItem, Playback, UserData};

use crate::{media::storage::MappedMember, request::caller::RequestContext, services::Services};

/// Wait this long for the index before showing what the preferred copy says.
const WITHIN: Duration = Duration::from_secs(2);

/// Complete `item`, which is one of `copies`, with what the index knows of all.
pub(crate) async fn complete_folder(
    state: &Services,
    context: &RequestContext,
    copies: &[MappedMember],
    item: &mut MediaItem,
) {
    if copies.len() < 2 {
        return;
    }
    let held = copies.iter().map(|copy| async move {
        let target = context.target(copy.server.id).ok()?;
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
        Counts::of(&contents).apply(item);
    }
}

/// What the servers that the caller can reach have together of merged shows and
/// seasons, by the key that all `copies` of one have. Left out are those that the
/// index does not know completely.
pub(crate) async fn count_shows<K: Clone + Eq + Hash>(
    state: &Services,
    context: &RequestContext,
    copies: &[(K, MappedMember)],
) -> HashMap<K, Counts> {
    let mut servers = HashMap::<_, (_, Vec<_>)>::new();
    for (number, (_, copy)) in copies.iter().enumerate() {
        let server = servers.entry(copy.server.id);
        let (_, shows) = server.or_insert_with(|| (&copy.server, Vec::new()));
        shows.push((ItemId::new(copy.mapping.original_media_id.as_str()), number));
    }
    let servers = servers.into_values().map(|(server, shows)| async move {
        let target = context.target(server.id).ok()?;
        let numbers: Vec<_> = shows.iter().map(|(_, number)| *number).collect();
        let account = target.session();
        let account = account.and_then(|session| state.indexer.account(session, server, false));
        let contents = match account {
            Some(account) => account.contents(state, shows).await,
            None => None,
        };
        Some((numbers, contents.unwrap_or_default()))
    });
    let Ok(servers) = tokio::time::timeout(WITHIN, join_all(servers)).await else {
        return HashMap::new();
    };
    let mut held = HashMap::<K, Option<Vec<Contents>>>::new();
    for (numbers, mut contents) in servers.into_iter().flatten() {
        for number in numbers {
            let show = held.entry(copies[number].0.clone());
            let show = show.or_insert_with(|| Some(Vec::new()));
            match (show.as_mut(), contents.remove(&number)) {
                (Some(show), Some(contents)) => show.push(contents),
                _ => *show = None,
            }
        }
    }
    let held = held.into_iter();
    held.filter_map(|(show, held)| Some((show, Counts::of(&held?))))
        .collect()
}
