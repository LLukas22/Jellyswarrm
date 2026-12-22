//! The catalog's view of a client operation that has no backend yet.
//! Authentication and authorization do not pick one. What a catalog URL means
//! is decided by [`CatalogQuery`].
use crate::application::{
    error::ApplicationError, media_services::MediaServices, request::input::OperationRequest,
};
use crate::protocol::url::{has_query_key, remove_query};
use jellyswarrm_catalog::{CatalogEndpoint, CatalogQuery};

impl OperationRequest {
    /// The preserved wire request is authoritative. Do not retain a second,
    /// independently mutable interpretation that can diverge after adaptation.
    pub(crate) fn catalog_query(&self) -> CatalogQuery {
        CatalogQuery::from_url(self.original_request.url())
    }

    pub(crate) async fn validate_catalog(
        &self,
        state: &MediaServices,
    ) -> Result<(), ApplicationError> {
        let url = self.original_request.url();
        if CatalogEndpoint::from_url(url) != CatalogEndpoint::Items || !has_query_key(url, &["Ids"])
        {
            return self.validate_access(url, &state.url_selection).await;
        }
        // RequestedItems authorizes each batch ID individually and omits forbidden entries.
        let mut access_url = url.clone();
        remove_query(&mut access_url, &["Ids"]);
        self.validate_access(&access_url, &state.url_selection)
            .await
    }
}
