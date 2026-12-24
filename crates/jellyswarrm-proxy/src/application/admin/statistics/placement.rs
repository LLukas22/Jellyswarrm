//! Move a title's copies to another virtual library. Only the host knows which
//! library holds a copy, so it is asked once, when the title is moved.
use super::{failed, StatisticsAdministration};
use crate::{
    domain::ids::ServerId,
    libraries::{
        service::{
            collection_types_compatible, normalize_library_id, LibraryGroup, LibraryIndex,
            TitlePlacement,
        },
        VirtualLibraryService,
    },
    servers::Server,
    statistics::rankings::RankedTitle,
};
use futures_util::{stream, StreamExt};
use jellyfin_api::JellyfinClient;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Item IDs and the libraries that hold them.
type Holders = HashMap<String, String>;

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Moved {
    pub(crate) copies: usize,
    /// Hosts that already keep the title in the chosen library.
    pub(crate) already_there: Vec<String>,
    pub(crate) failed: Vec<(String, &'static str)>,
}

/// Libraries a title can move to. One without a backend library is never
/// shown to anyone, so titles in it could not be found.
pub(crate) fn destinations(
    index: &LibraryIndex,
    series: bool,
) -> impl Iterator<Item = &LibraryGroup> {
    let kind = if series { "tvshows" } else { "movies" };
    index
        .groups
        .iter()
        .filter(move |(group, members)| {
            !members.is_empty()
                && collection_types_compatible(group.collection_type.as_deref(), kind)
        })
        .map(|(group, _)| group)
}

impl StatisticsAdministration {
    /// Moves the copies on `host`, or on every host. `None` if the library
    /// cannot take this title.
    pub(crate) async fn move_title(
        &self,
        libraries: &VirtualLibraryService,
        title: &RankedTitle,
        host: Option<i64>,
        group: &str,
    ) -> Result<Option<Moved>, sqlx::Error> {
        let index = libraries.index().await?;
        if !destinations(&index, title.series).any(|library| library.virtual_id == group) {
            return Ok(None);
        }
        let mut known = HashMap::<_, HashSet<_>>::new();
        for library in libraries.list_discovered_libraries().await? {
            let ids = known.entry(library.server_id).or_default();
            ids.insert(library.original_library_id);
        }
        let mut hosts = BTreeMap::<i64, Vec<String>>::new();
        for (server, item) in &title.copies {
            if host.is_none_or(|host| host == *server) {
                hosts.entry(*server).or_default().push(item.clone());
            }
        }
        let mut servers = Vec::new();
        for (id, items) in hosts {
            if let Some(server) = self.servers.get_server_by_id(ServerId::new(id)).await? {
                servers.push((known.remove(&server.id).unwrap_or_default(), server, items));
            }
        }
        let answers = stream::iter(servers)
            .map(|(known, server, items)| async move {
                let holders = self.holders(&server, &items, &known).await;
                (server, items, holders)
            })
            .buffered(4)
            .collect::<Vec<_>>()
            .await;

        let mut moved = Moved::default();
        let mut placements = Vec::new();
        let mut at_home = Vec::new();
        for (server, items, holders) in answers {
            let holders = match holders {
                Ok(holders) => holders,
                Err(reason) => {
                    moved.failed.push((server.name, reason));
                    continue;
                }
            };
            let before = placements.len();
            for item in &items {
                let Some(library) = holders.get(item) else {
                    continue;
                };
                let home = index.assignment(server.id, library);
                if home.is_some_and(|home| home.virtual_id == group) {
                    at_home.push((server.id, item.clone()));
                } else {
                    placements.push(TitlePlacement {
                        server_id: server.id,
                        original_item_id: item.clone(),
                        original_library_id: library.clone(),
                        group_virtual_id: group.to_owned(),
                    });
                }
            }
            if holders.len() < items.len() {
                let reason = "Could not tell which library holds it";
                moved.failed.push((server.name, reason));
            } else if placements.len() == before {
                moved.already_there.push(server.name);
            }
        }
        moved.copies = placements.len();
        // An earlier move may have taken a copy out of the chosen library.
        if !at_home.is_empty() {
            libraries.reset_titles(&at_home).await?;
        }
        if !placements.is_empty() {
            libraries.place_titles(&placements).await?;
        }
        Ok(Some(moved))
    }

    /// Reads as the saved administrator, or else as linked users until one of
    /// them sees every item.
    async fn holders(
        &self,
        server: &Server,
        items: &[String],
        known: &HashSet<String>,
    ) -> Result<Holders, &'static str> {
        let mut found = Holders::new();
        if let Some((client, user)) = self.sign_in_as_admin(server).await? {
            let result = find(&client, &user.id, items, known, &mut found).await;
            let _ = client.logout().await;
            return result.map(|()| found);
        }
        let users = self
            .users
            .mapped_users(server.id)
            .await
            .map_err(|_| "Credential lookup failed")?;
        let mut issue = "No admin or linked user account";
        for user in users {
            let Ok(login) = self.views.sign_in(&user.id, server).await else {
                issue = "No linked user could sign in";
                continue;
            };
            let result = find(&login.client, &login.user.id, items, known, &mut found).await;
            login.close().await;
            match result {
                Ok(()) if found.len() == items.len() => return Ok(found),
                Ok(()) => {}
                Err(reason) => issue = reason,
            }
        }
        if found.is_empty() {
            Err(issue)
        } else {
            Ok(found)
        }
    }
}

/// Adds the items this account can see. Another account may see the rest.
async fn find(
    client: &JellyfinClient,
    user: &str,
    items: &[String],
    known: &HashSet<String>,
    found: &mut Holders,
) -> Result<(), &'static str> {
    for item in items {
        if found.contains_key(item) {
            continue;
        }
        let folders = client
            .get_ancestors(user, item)
            .await
            .map_err(|error| failed(error.into()))?;
        let mut folders = folders
            .iter()
            .map(|folder| normalize_library_id(&folder.id));
        if let Some(library) = folders.find(|folder| known.contains(folder)) {
            found.insert(item.clone(), library);
        }
    }
    Ok(())
}
