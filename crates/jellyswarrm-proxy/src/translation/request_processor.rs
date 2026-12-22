//! Translate virtual IDs and sharing permissions in outgoing JSON request bodies.
use anyhow::Context;
use serde_json::Value;

use super::{
    field_matcher::{ID_FIELDS, MEDIA_ID_LIST_PARENT_FIELDS, USER_FIELDS},
    json_processor::{walk, Field, ProcessingErrors},
    user_ids::BackendUserIds,
    MixedServerSelection, ProcessingError,
};
use crate::auth::service::AuthorizationSession;
use crate::protocol::body::{json_body, set_json_body};
use crate::servers::storage::Server;
use crate::{auth::UserAuthorizationService, media::MediaStorageService};
use jellyswarrm_media::{ServerId, VirtualItemId};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

pub(crate) struct RequestProcessor {
    media_storage: Arc<MediaStorageService>,
    user_ids: BackendUserIds,
}

impl RequestProcessor {
    pub(crate) fn new(
        media_storage: Arc<MediaStorageService>,
        authorization: Arc<UserAuthorizationService>,
    ) -> Self {
        Self {
            media_storage,
            user_ids: BackendUserIds::new(authorization),
        }
    }

    /// Translate the JSON body of `request`. Other bodies are forwarded as sent.
    pub(crate) async fn translate_request(
        &self,
        request: &mut reqwest::Request,
        context: &RequestProcessingContext,
    ) -> Result<(), ProcessingError> {
        let Some(mut body) = json_body(request) else {
            return Ok(());
        };
        if self
            .translate(&mut body, context)
            .await
            .map_err(|errors| ProcessingError::RequestBody(errors.into()))?
        {
            set_json_body(request, &body)?;
        }
        Ok(())
    }

    /// Returns whether `body` changed. A failure leaves it as it was.
    async fn translate(
        &self,
        body: &mut Value,
        context: &RequestProcessingContext,
    ) -> Result<bool, ProcessingErrors> {
        let mut wanted = BTreeMap::new();
        walk(body, |field, value| {
            if let Some(id) = named_id(field, value) {
                wanted.entry(id).or_insert_with(|| field.to_string());
            }
            Ok(None)
        })?;
        let mut backend_ids = HashMap::new();
        let mut causes = Vec::new();
        for (id, path) in wanted {
            match self.backend_id(&id, &path, context).await {
                Ok(Some(backend_id)) => {
                    backend_ids.insert(id, backend_id);
                }
                Ok(None) => {}
                Err(error) => causes.push(error),
            }
        }
        ProcessingErrors::check(causes)?;
        if backend_ids.is_empty() {
            return Ok(false);
        }
        walk(body, |field, value| {
            if let Some(backend_id) = named_id(field, value).and_then(|id| backend_ids.get(&id)) {
                *value = Value::String(backend_id.clone());
            }
            Ok(None)
        })?;
        Ok(true)
    }

    /// `None` keeps an ID the target server does not know.
    async fn backend_id(
        &self,
        (kind, id): &(IdKind, String),
        path: &str,
        context: &RequestProcessingContext,
    ) -> anyhow::Result<Option<String>> {
        if *kind == IdKind::User {
            let session = context.session.as_ref();
            let id = self.user_ids.resolve(id, session, context.server.id);
            return Ok(Some(id.await?));
        }
        let found = self
            .media_id_on_server(id, context.server.id)
            .await
            .with_context(|| format!("Media ID lookup failed at {path}"))?;
        if found.is_none() && *kind == IdKind::Listed {
            return Err(MixedServerSelection::Playlist.into());
        }
        Ok(found)
    }

    async fn media_id_on_server(
        &self,
        id: &str,
        server_id: ServerId,
    ) -> Result<Option<String>, sqlx::Error> {
        let (id, media) = (VirtualItemId::from(id), &self.media_storage);
        let mapping = match media.get_media_mapping_by_virtual(&id).await? {
            Some(mapping) => Some(mapping).filter(|mapping| mapping.server_id == server_id),
            None => media.member_on_server(&id, server_id).await?,
        };
        Ok(mapping.map(|mapping| mapping.original_media_id.into_string()))
    }
}

/// The backend an outgoing body is translated for.
pub(crate) struct RequestProcessingContext {
    pub(crate) server: Server,
    /// The caller's session on `server`, used to map user IDs.
    pub(crate) session: Option<AuthorizationSession>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum IdKind {
    /// Part of a selection such as `Ids`, which the server must have entirely.
    Listed,
    Media,
    User,
}

fn named_id(field: &Field<'_>, value: &Value) -> Option<(IdKind, String)> {
    let id = value.as_str()?;
    let kind = if field.is_item_of(MEDIA_ID_LIST_PARENT_FIELDS) {
        IdKind::Listed
    } else if field.is_named(ID_FIELDS) {
        IdKind::Media
    } else if field.is_named(USER_FIELDS) {
        IdKind::User
    } else {
        return None;
    };
    Some((kind, id.to_owned()))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, sync::Arc};

    use serde_json::json;
    use sqlx::SqlitePool;

    use super::*;
    use crate::{application::media_services::MediaServices, test_support::MediaFixture};
    use crate::{
        auth::service::UserAuthorizationService,
        config::{AppConfig, MediaStreamingMode},
        media::storage::{MediaCatalogSnapshot, MediaStorageService},
        persistence::MIGRATOR,
        protocol::device::Device,
        servers::storage::ServerStorageService,
        servers::url::ServerUrl,
    };
    use jellyswarrm_media::{MediaAlias, MediaKind, MediaObservation, MediaProvider, ServerId};

    async fn processor_fixture() -> (MediaServices, SqlitePool) {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let media = MediaFixture::new(pool.clone(), AppConfig::default()).services;
        (media, pool)
    }

    fn test_server() -> Server {
        let now = chrono::Utc::now();
        Server {
            id: ServerId::new(1),
            name: "Test Server".to_string(),
            url: ServerUrl::parse("http://server.example:8096").unwrap(),
            priority: 0,
            media_streaming_mode: MediaStreamingMode::Redirect,
            created_at: now,
            updated_at: now,
        }
    }

    fn test_session() -> AuthorizationSession {
        AuthorizationSession {
            user_id: "proxy-user".into(),
            device: Device {
                client: "Test".to_string(),
                device: "Test Device".to_string(),
                device_id: "device-id".to_string(),
                version: "1".to_string(),
            },
            upstream_device_id: None,
            jellyfin_token: "server-token".to_string(),
            original_user_id: "upstream-user".to_string(),
        }
    }

    #[tokio::test]
    async fn body_transformation_preserves_media_list_and_user_storage_causes() {
        let (data, pool) = processor_fixture().await;
        let processors = data.translation.clone();
        let context = RequestProcessingContext {
            server: test_server(),
            session: None,
        };
        pool.close().await;
        for payload in [
            json!({"ItemId": "item"}),
            json!({"Ids": ["item"]}),
            json!({"UserId": "user"}),
        ] {
            let mut request = reqwest::Client::new()
                .post("http://proxy/BodyLookup")
                .json(&payload)
                .build()
                .unwrap();
            let error = processors
                .request_processor
                .translate_request(&mut request, &context)
                .await
                .unwrap_err();
            let crate::translation::ProcessingError::RequestBody(cause) = error else {
                panic!("expected retained processing failure, got {error:?}");
            };
            assert!(crate::translation::ProcessingErrors::contains_cause::<
                sqlx::Error,
            >(cause.as_ref()));
            let fields = cause
                .downcast_ref::<crate::translation::ProcessingErrors>()
                .unwrap();
            assert!(fields.causes.iter().any(|cause| {
                crate::translation::ProcessingErrors::contains_cause::<sqlx::Error>(cause.as_ref())
            }));
        }
    }

    #[tokio::test]
    async fn playlist_body_lists_preserve_duplicates_aliases_and_reject_unavailable_ids() {
        let (data, _) = processor_fixture().await;
        let id = data
            .server_storage
            .add_server(
                "first",
                "http://first.example",
                100,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();
        let server = data
            .server_storage
            .get_server_by_id(id)
            .await
            .unwrap()
            .unwrap();
        let context = RequestProcessingContext {
            server: server.clone(),
            session: None,
        };
        let requests =
            RequestProcessor::new(data.media_storage.clone(), data.user_authorization.clone());
        // HTTP tests own lifecycle and URL routing. Exercise body-list rejection
        // directly here because HTTP validation can reject before processing.
        let mut ids = Vec::new();
        for original in ["song", "entry-1", "entry-2"] {
            ids.push(
                data.media_storage
                    .get_or_create_media_mapping(&original.into(), &server)
                    .await
                    .unwrap()
                    .virtual_media_id
                    .into_string(),
            );
        }
        let mut create = json!({"Ids":[ids[0], ids[0]]});
        requests.translate(&mut create, &context).await.unwrap();
        assert_eq!(create, json!({"Ids":["song", "song"]}));
        let mut remove = json!({"EntryIds":[ids[1], ids[2]], "PlaylistItemIds":[ids[1], ids[2]]});
        requests.translate(&mut remove, &context).await.unwrap();
        assert_eq!(
            remove,
            json!({"EntryIds":["entry-1", "entry-2"], "PlaylistItemIds":["entry-1", "entry-2"]})
        );
        let foreign_server_id = data
            .server_storage
            .add_server(
                "second",
                "http://second.example",
                100,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();
        let foreign_server = data
            .server_storage
            .get_server_by_id(foreign_server_id)
            .await
            .unwrap()
            .unwrap();
        let foreign_id = data
            .media_storage
            .get_or_create_media_mapping(&"foreign-song".into(), &foreign_server)
            .await
            .unwrap()
            .virtual_media_id;
        for (case, unavailable_id) in [
            ("foreign server", foreign_id.as_str()),
            ("unknown", "unknown"),
        ] {
            let mut body = json!({"Ids":[ids[0], unavailable_id]});
            let error = requests
                .translate(&mut body, &context)
                .await
                .expect_err(case);
            assert!(
                error.to_string().contains("mixed-server"),
                "{case}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn recipient_body_fields_accept_uuid_formats_and_nested_case_aliases() {
        let (data, _) = processor_fixture().await;
        let server_id = data
            .server_storage
            .add_server(
                "first",
                "http://server.example:8096",
                100,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();
        let server = data
            .server_storage
            .get_server_by_id(server_id)
            .await
            .unwrap()
            .unwrap();
        let user = data
            .user_authorization
            .create_user("recipient", &"password".into())
            .await
            .unwrap();
        data.user_authorization
            .add_server_mapping(
                &user.id,
                server.url.as_str(),
                "recipient",
                &"password".into(),
                Some(&user.local_credential.mapping_key()),
            )
            .await
            .unwrap();
        data.user_authorization
            .bind_fixture_login(
                &user.id,
                &server,
                &test_session().to_authorization(),
                "recipient-token".into(),
                "upstream-recipient".into(),
                None,
            )
            .await
            .unwrap();
        let context = RequestProcessingContext {
            server: server.clone(),
            session: Some(test_session()),
        };
        let requests =
            RequestProcessor::new(data.media_storage.clone(), data.user_authorization.clone());
        let uuid = uuid::Uuid::parse_str(&user.id).unwrap();
        for id in [
            uuid.simple().to_string(),
            uuid.hyphenated().to_string(),
            uuid.simple().to_string().to_uppercase(),
            uuid.hyphenated().to_string().to_uppercase(),
        ] {
            for key in ["UserId", "userId", "USERID"] {
                let mut body = json!({key: id, "Users": [{key: id}]});
                let claims =
                    crate::translation::request_analyzer::body_claims(&mut body, None).unwrap();
                assert_eq!(claims.found_user_ids.len(), 2);
                for id in &claims.found_user_ids {
                    let resolved = data.user_authorization.get_user_by_id(id).await.unwrap();
                    assert_eq!(resolved.unwrap().id, user.id);
                }
                requests.translate(&mut body, &context).await.unwrap();
                assert_eq!(body[key], "upstream-recipient");
                assert_eq!(body["Users"][0][key], "upstream-recipient");
            }
        }
    }

    #[tokio::test]
    async fn user_id_rewrite_marks_request_body_modified() {
        let data = processor_fixture().await.0;
        let processor =
            RequestProcessor::new(data.media_storage.clone(), data.user_authorization.clone());
        let context = RequestProcessingContext {
            server: test_server(),
            session: Some(test_session()),
        };
        let mut payload = json!({ "UserId": "proxy-user" });

        let modified = processor.translate(&mut payload, &context).await.unwrap();

        assert!(modified);
        assert_eq!(payload["UserId"], "upstream-user");
    }

    #[tokio::test]
    async fn missing_media_mapping_is_not_a_database_failure() {
        let (data_context, pool) = processor_fixture().await;
        let processor = RequestProcessor::new(
            data_context.media_storage.clone(),
            data_context.user_authorization.clone(),
        );
        let context = RequestProcessingContext {
            server: test_server(),
            session: None,
        };
        let mut payload = json!({ "ItemId": "missing-id" });
        let original = payload.clone();

        assert_eq!(
            processor
                .media_id_on_server("missing-id", context.server.id)
                .await
                .unwrap(),
            None
        );
        let modified = processor.translate(&mut payload, &context).await.unwrap();
        assert!(!modified);
        assert_eq!(payload, original);

        pool.close().await;

        // Known misses are cached; an ID not looked up before needs the database.
        let mut payload = json!({ "ItemId": "unseen-id" });
        let original = payload.clone();
        assert!(matches!(
            processor
                .media_id_on_server("unseen-id", context.server.id)
                .await,
            Err(sqlx::Error::PoolClosed)
        ));
        assert!(matches!(
            processor
                .media_id_on_server("other-unseen-id", context.server.id)
                .await,
            Err(sqlx::Error::PoolClosed)
        ));
        let error = processor
            .translate(&mut payload, &context)
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("Media ID lookup failed at ItemId"));
        assert!(matches!(
            error.causes[0].downcast_ref::<sqlx::Error>(),
            Some(sqlx::Error::PoolClosed)
        ));
        assert_eq!(payload, original);
    }

    #[tokio::test]
    async fn aggregate_item_id_is_rewritten_for_the_selected_server() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let server_storage = ServerStorageService::new(pool.clone());
        let server_id = server_storage
            .add_server(
                "Server",
                "http://server.example:8096",
                100,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();
        let server = server_storage
            .get_server_by_id(server_id)
            .await
            .unwrap()
            .unwrap();
        let media_storage = MediaStorageService::new(pool.clone());
        let mapping = media_storage
            .get_or_create_media_mapping(&"upstream-item".into(), &server)
            .await
            .unwrap();
        let alias = MediaAlias {
            provider: MediaProvider::Tmdb,
            kind: MediaKind::Movie,
            provider_id: "42".to_string(),
        };
        let generation = media_storage.begin_media_reconciliation().await.unwrap();
        let aggregate_id = media_storage
            .reconcile_media_catalog(
                "configured:library:user",
                generation,
                &[MediaCatalogSnapshot {
                    source_key: "server:library".to_string(),
                    server_id: server.id,
                    complete: true,
                    observations: vec![MediaObservation {
                        virtual_media_id: mapping.virtual_media_id.clone(),
                        kind: MediaKind::Movie,
                        aliases: BTreeSet::from([alias]),
                    }],
                }],
                true,
            )
            .await
            .unwrap()
            .remove(&mapping.virtual_media_id)
            .unwrap()
            .virtual_media_id
            .into_string();
        let processor = RequestProcessor::new(
            Arc::new(media_storage),
            Arc::new(UserAuthorizationService::new(pool)),
        );
        let context = RequestProcessingContext {
            server,
            session: None,
        };
        let mut payload = json!({ "ItemId": aggregate_id, "Ids": [aggregate_id] });

        let modified = processor.translate(&mut payload, &context).await.unwrap();

        assert!(modified);
        assert_eq!(payload["ItemId"], "upstream-item");
        assert_eq!(payload["Ids"], json!(["upstream-item"]));
    }
}
