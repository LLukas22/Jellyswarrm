use super::{
    page::restore_token_text,
    plan::{depends_on_user_data, hash_request_identity},
    *,
};
use crate::application::catalog::snapshots::SHARED_TOKEN;
use sha2::{Digest, Sha256};

#[test]
fn index_reads_match_whole_paths_in_any_casing() {
    let named = |directory, name: &str| {
        Some(IndexRead::Named {
            directory,
            name: name.into(),
        })
    };
    let projection = |projection| Some(IndexRead::Projection(projection));
    for (path, expected) in [
        ("/Items/Counts", projection(Projection::Counts)),
        ("/iTeMs/cOuNtS/", projection(Projection::Counts)),
        ("/search/hints", projection(Projection::Hints)),
        ("/Shows/UPCOMING", projection(Projection::Upcoming)),
        ("/Trailers/", projection(Projection::Trailers)),
        ("/GENRES/Film%20Noir", named("Genres", "Film%20Noir")),
        ("/musicgenres/Rock", named("MusicGenres", "Rock")),
        ("/Artists/A", named("Artists", "A")),
        ("/Persons/A", named("Persons", "A")),
        ("/Studios/A", named("Studios", "A")),
        ("/Years/1999", named("Years", "1999")),
        (
            "/UserItems/id/userdata",
            Some(IndexRead::UserData { item: "id".into() }),
        ),
        // The owner answers these, whatever the index holds.
        ("/Items/id", None),
        ("/Items/id/Ancestors", None),
        ("/Items/Counts/Extra", None),
        ("/Users/id/Items/Counts", None),
        ("/Items/id/Trailers", None),
        ("/Genres/Drama/Images/Primary", None),
        ("/UserItems/id/Rating", None),
        ("/UserItems/id/UserData/Extra", None),
        ("/Genres", None),
        ("/Search", None),
        ("/", None),
    ] {
        assert_eq!(IndexRead::from_path(path), expected, "{path}");
    }
}

#[test]
fn restoring_the_token_encodes_each_url_occurrence() {
    let value = serde_json::json!({
        "Items": [{"Url": format!("/Items/a/Images?api_key={SHARED_TOKEN}&x={SHARED_TOKEN}")}],
        "Plain": "untouched",
    });
    let json = serde_json::to_vec(&value).unwrap();
    let restored = restore_token_text(&json, "to/ken+=1");
    let parsed: serde_json::Value = serde_json::from_slice(&restored).unwrap();
    assert_eq!(
        parsed["Items"][0]["Url"],
        "/Items/a/Images?api_key=to%2Fken%2B%3D1&x=to%2Fken%2B%3D1"
    );
    assert!(!std::str::from_utf8(&restored)
        .unwrap()
        .contains(SHARED_TOKEN));
    let plain = br#"{"a":"b"}"#.to_vec();
    assert_eq!(restore_token_text(&plain, "token"), plain);
}

fn request_identity(path: &str, viewer: &str, token: &str) -> String {
    let mut request = reqwest::Request::new(
        reqwest::Method::GET,
        url::Url::parse(&format!("http://proxy{path}")).unwrap(),
    );
    request
        .headers_mut()
        .insert("X-Emby-Token", token.parse().unwrap());
    let context = crate::application::request::context::RequestContext::new(
        &request,
        None,
        None,
        None,
        Some(crate::libraries::service::VirtualLibraryAccessScope::new(
            viewer,
            [],
        )),
    );
    let request = OperationRequest {
        original_request: request,
        context,
        body_analysis: None,
    };
    let mut hash = Sha256::new();
    hash_request_identity(
        &mut hash,
        &request,
        "library",
        !token.is_empty(),
        &request.catalog_query().identity(),
    );
    hex::encode(hash.finalize())
}

#[test]
fn canonical_keys_preserve_mixed_case_duplicate_sort_precedence() {
    let original = request_identity("/Items?sortBy=AlbumArtist&SortBy=DateCreated,SortName&sortOrder=Ascending&SortOrder=Descending,Ascending&Limit=1", "viewer", "token");
    let same = request_identity("/Items?StartIndex=1&sortOrder=Ascending&SortOrder=Descending,Ascending&sortBy=AlbumArtist&SortBy=DateCreated,SortName", "viewer", "token");
    let reversed = request_identity("/Items?SortBy=DateCreated,SortName&sortBy=AlbumArtist&SortOrder=Descending,Ascending&sortOrder=Ascending", "viewer", "token");
    assert_eq!(original, same);
    assert_ne!(original, reversed);
}

#[test]
fn canonical_keys_share_pages_and_sessions_but_isolate_viewers_and_extensions() {
    let base = request_identity("/Items?ParentId=p&Limit=2&Future=a", "viewer", "secret-a");
    assert_eq!(
        base,
        request_identity(
            "/Items?Future=a&StartIndex=2&ParentId=p&Limit=7",
            "viewer",
            "secret-a"
        )
    );
    assert_ne!(
        base,
        request_identity("/Items?ParentId=p&Future=a", "other", "secret-a")
    );
    // Every session of a viewer shares the listing, whichever way the
    // token is passed.
    assert_eq!(
        base,
        request_identity("/Items?ParentId=p&Future=a", "viewer", "secret-b")
    );
    assert_eq!(
        base,
        request_identity(
            "/Items?ParentId=p&Future=a&api_key=secret-c",
            "viewer",
            "secret-b"
        )
    );
    assert_ne!(
        base,
        request_identity("/Items?ParentId=p&Future=b", "viewer", "secret-a")
    );
}

#[test]
fn user_data_queries_are_recognized() {
    let depends = |query: &str| {
        depends_on_user_data(&CatalogQuery::from_url(
            &url::Url::parse(&format!("http://proxy/Items?{query}")).unwrap(),
        ))
    };
    for query in [
        "Filters=IsUnplayed",
        "filters=IsFolder,IsFavorite",
        "SortBy=DatePlayed",
        "sortBy=seriesdateplayed",
        "SortBy=SortName,IsFavoriteOrLiked",
        "IsPlayed=false",
        "isFavorite=true",
    ] {
        assert!(depends(query), "{query}");
    }
    for query in [
        "Filters=IsFolder",
        "SortBy=SortName",
        "ParentId=library&Recursive=true",
    ] {
        assert!(!depends(query), "{query}");
    }
}
