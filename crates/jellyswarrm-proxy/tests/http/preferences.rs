//! userSettings.js uses a client-owned key, not a backend item identity.
use super::*;
use wiremock::{
    matchers::{body_json, method, path, path_regex, query_param},
    Mock, ResponseTemplate,
};

pub(super) const ROUTES: &[(&str, &str)] = &[
    ("GET", "/DisplayPreferences/usersettings"),
    ("POST", "/DisplayPreferences/usersettings"),
    ("POST", "/Users/{userId}/Configuration"),
    ("POST", "/Users/Configuration"),
];

contract_test!(
    user_settings_read_write_preserves_preferences_and_translates_user,
    preferences_contract
);

async fn preferences_contract() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    let prefs = json!({"CustomPrefs":{"subtitleMode":"Smart","enableNextVideoInfoOverlay":"true"},"SortBy":"SortName","SortOrder":"Ascending"});
    Mock::given(method("GET"))
        .and(path("/DisplayPreferences/usersettings"))
        .and(query_param("UserId", "backend-user-0"))
        .and(query_param("Client", "emby"))
        .respond_with(ResponseTemplate::new(200).set_body_json(prefs.clone()))
        .expect(1)
        .mount(&f.upstreams[0])
        .await;
    Mock::given(method("POST"))
        .and(path("/DisplayPreferences/usersettings"))
        .and(query_param("UserId", "backend-user-0"))
        .and(query_param("Client", "emby"))
        .and(body_json(prefs.clone()))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&f.upstreams[0])
        .await;
    let endpoint = format!(
        "/DisplayPreferences/usersettings?UserId={}&Client=emby",
        f.user.id
    );
    let response = f
        .request(reqwest::Method::GET, &endpoint, &f.user, "tv")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await.unwrap(), prefs);
    let response = f
        .request(reqwest::Method::POST, &endpoint, &f.user, "tv")
        .json(&prefs)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(f.upstreams[1].received_requests().await.unwrap().is_empty());
}

scenario_test!(
    home_preferences_order_and_hide_virtual_views,
    home_preferences_contract
);

async fn home_preferences_contract(scenario: Scenario) {
    let f = Fixture::for_scenario(scenario).await;
    f.healthy().await;
    let library = |id: u8, name: &str, kind: &str| {
        json!({"Id": format!("{id:032x}"), "Name": name, "SortName": name,
               "Type": "CollectionFolder", "CollectionType": kind})
    };
    let movies = library(1, "Movies", "movies");
    let playlists = library(2, "Playlists", "playlists");
    let shows = library(3, "TV", "tvshows");
    let movies_archive = library(4, "Movies_Archive", "movies");
    let tv_archive = library(5, "TV_Archive", "tvshows");
    let mut archive = vec![
        movies_archive,
        tv_archive,
        library(7, "Upstream hidden", "boxsets"),
    ];
    if scenario.merged() {
        // The saved order must work for a virtual library with two members.
        archive.push(library(6, "TV", "tvshows"));
    }
    for (upstream, items) in f
        .upstreams
        .iter()
        .zip([vec![movies, playlists, shows], archive])
    {
        Mock::given(method("GET"))
            .and(path_regex("(?i)/(UserViews|Users/[^/]+/Views)$"))
            .respond_with(move |request: &wiremock::Request| {
                let include_hidden = request.url.query_pairs().any(|(key, value)| {
                    key.eq_ignore_ascii_case("IncludeHidden") && value.eq_ignore_ascii_case("true")
                });
                let items: Vec<_> = items
                    .iter()
                    .filter(|item| include_hidden || item["Name"] != "Upstream hidden")
                    .collect();
                ResponseTemplate::new(200).set_body_json(
                    json!({"TotalRecordCount": items.len(), "StartIndex": 0, "Items": items}),
                )
            })
            .mount(upstream)
            .await;
    }

    let read_views = async |path: &str| {
        f.request(reqwest::Method::GET, path, &f.user, "tv")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    let before = read_views("/UserViews?includeHidden=true").await;
    let id_for = |name: &str| {
        before["Items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| {
                let label = item["Name"].as_str().unwrap();
                label.split(" [").next() == Some(name)
            })
            .unwrap()["Id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let ids = ["TV", "Movies", "TV_Archive", "Movies_Archive", "Playlists"].map(id_for);

    let get = reqwest::Method::GET;
    let post = reqwest::Method::POST;
    let backend_config = json!({"OrderedViews":["00000000000000000000000000000001"],
                                "MyMediaExcludes":[], "RememberAudioSelections":false});
    let profile = json!({"Id":"backend-user-0", "Name":"alice","ServerId":"one",
                         "Policy":{"IsAdministrator":false,"SyncPlayAccess":"None"},
                         "Configuration":backend_config});
    let backend_user = path_regex("(?i)/Users/(Me|backend-user-0)$");
    Mock::given(method("GET"))
        .and(backend_user)
        .respond_with(ResponseTemplate::new(200).set_body_json(profile.clone()))
        .mount(&f.upstreams[0])
        .await;
    let mut forwarded = backend_config;
    forwarded["RememberAudioSelections"] = true.into();
    Mock::given(method("POST"))
        .and(path("/Users/backend-user-0/Configuration"))
        .and(body_json(forwarded))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&f.upstreams[0])
        .await;

    let configuration = format!("/Users/{}/Configuration", f.user.id);
    let save = f
        .request(post.clone(), &configuration, &f.user, "web")
        .json(&json!({"OrderedViews":ids, "MyMediaExcludes":[ids[4]],
                      "RememberAudioSelections":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(save.status(), StatusCode::NO_CONTENT);

    for path in ["/Users/Me".to_owned(), format!("/Users/{}", f.user.id)] {
        let viewer: Value = f
            .request(get.clone(), &path, &f.user, "web")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(viewer["Configuration"]["OrderedViews"], json!(ids));
        assert_eq!(viewer["Configuration"]["MyMediaExcludes"], json!([ids[4]]));
        assert_eq!(viewer["Configuration"]["RememberAudioSelections"], false);
    }

    let view_ids = |value: &Value| {
        value["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["Id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    for path in [
        "/UserViews?IncludeHidden=false".to_owned(),
        format!("/Users/{}/Views", f.user.id),
    ] {
        let visible = read_views(&path).await;
        assert_eq!(view_ids(&visible), &ids[..4]);
        assert_eq!(visible["TotalRecordCount"], 4);
    }
    let all = read_views("/UserViews?includeHidden=true").await;
    assert_eq!(
        view_ids(&all),
        [&ids[..], &[id_for("Upstream hidden")]].concat()
    );
    let page = read_views("/UserViews?StartIndex=2&Limit=1").await;
    assert_eq!(view_ids(&page), &ids[2..3]);
    assert_eq!(page["TotalRecordCount"], 4);
    assert_eq!(page["StartIndex"], 2);

    for (index, upstream) in f.upstreams.iter().enumerate() {
        let backend_id = format!("backend-user-{index}");
        let mut upstream_profile = profile.clone();
        upstream_profile["Id"] = backend_id.clone().into();
        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "User": upstream_profile,
                "ServerId": "one",
                "AccessToken": format!("fresh-token-{index}"),
                "SessionInfo": {"UserId":backend_id,"UserName":"alice","ServerId":"one"}
            })))
            .mount(upstream)
            .await;
    }
    let mut fresh_tv = Authorization {
        client: "Jellyfin for Android TV".into(),
        device: "New TV".into(),
        device_id: "new-tv".into(),
        version: "0.20.3".into(),
        token: None,
    };
    let http = reqwest::Client::new();
    let login: Value = http
        .post(format!("{}/Users/AuthenticateByName", f.url))
        .header("Authorization", fresh_tv.to_header_value())
        .json(&json!({"Username":"alice","Pw":"password"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(login["User"]["Configuration"]["OrderedViews"], json!(ids));
    assert_eq!(
        login["User"]["Configuration"]["MyMediaExcludes"],
        json!([ids[4]])
    );
    fresh_tv.token = login["AccessToken"].as_str().map(str::to_owned);
    let tv_views = async || {
        http.get(format!("{}/UserViews", f.url))
            .header("Authorization", fresh_tv.to_header_value())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    assert_eq!(view_ids(&tv_views().await), &ids[..4]);

    let save = f
        .request(post.clone(), "/Users/Configuration", &f.user, "web")
        .json(&json!({"myMediaExcludes":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(save.status(), StatusCode::NO_CONTENT);
    assert_eq!(view_ids(&read_views("/UserViews").await), ids);

    // The already signed-in TV must see the web save on its very next request.
    assert_eq!(view_ids(&tv_views().await), ids);

    let denied = f
        .request(post, &configuration, &f.other, "other")
        .json(&json!({"OrderedViews":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(view_ids(&read_views("/UserViews").await), ids);
}
