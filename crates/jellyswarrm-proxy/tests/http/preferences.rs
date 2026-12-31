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
    let movies_id = movies["Id"].as_str().unwrap().to_owned();
    let playlists = library(2, "Playlists", "playlists");
    let shows = library(3, "TV", "tvshows");
    let movies_archive = library(4, "Movies_Archive", "movies");
    let tv_archive = library(5, "TV_Archive", "tvshows");
    let mut archive = vec![
        movies_archive,
        tv_archive,
        library(7, "Upstream hidden", "boxsets"),
    ];
    let second_tv = library(6, "TV", "tvshows");
    if scenario.merged() {
        archive.push(second_tv.clone());
    }
    let servers = f.state.server_storage.list_servers().await.unwrap();
    for (upstream, items) in f
        .upstreams
        .iter()
        .zip([vec![movies, playlists, shows], archive])
    {
        let second_tv = second_tv.clone();
        Mock::given(method("GET"))
            .and(path_regex("(?i)/(UserViews|Users/[^/]+/Views)$"))
            .respond_with(move |request: &wiremock::Request| {
                let include_hidden = request.url.query_pairs().any(|(key, value)| {
                    key.eq_ignore_ascii_case("IncludeHidden") && value.eq_ignore_ascii_case("true")
                });
                let items: Vec<_> = items
                    .iter()
                    .filter(|item| {
                        include_hidden
                            || (item["Name"] != "Upstream hidden" && item["Id"] != second_tv["Id"])
                    })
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
    let view_ids = |value: &Value| {
        value["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["Id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };

    let ids = ["TV", "Movies", "TV_Archive", "Movies_Archive", "Playlists"].map(id_for);
    let upstream_hidden = id_for("Upstream hidden");
    assert!(!view_ids(&read_views("/UserViews").await).contains(&upstream_hidden));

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
    // Order alone leaves the backend's My Media exclusions in force.
    f.request(post.clone(), &configuration, &f.user, "web")
        .json(&json!({"OrderedViews":ids}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(view_ids(&read_views("/UserViews").await), ids);

    if scenario.merged() {
        // Reopening the editor after a normal Home read must still resolve both TV sources.
        use crate::libraries::service::{VirtualLibraryAccessScope, VirtualLibraryResolution};
        let editor = read_views("/UserViews?includeHidden=true").await;
        assert_eq!(editor["Items"][0]["Id"], ids[0]);
        let scope = VirtualLibraryAccessScope::new(&f.user.id, servers.iter().map(|s| s.id));
        let tv = f
            .state
            .virtual_library_service
            .resolve(&ids[0], Some(&scope))
            .await
            .unwrap();
        assert!(
            matches!(tv, VirtualLibraryResolution::Resolved(group) if group.members.len() == 2)
        );
    }

    // Once saved here, only the proxy's exclusions apply to the combined list.
    let visible = [&ids[..4], std::slice::from_ref(&upstream_hidden)].concat();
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

    for path in [
        "/UserViews?IncludeHidden=false".to_owned(),
        format!("/Users/{}/Views", f.user.id),
    ] {
        let home = read_views(&path).await;
        assert_eq!(view_ids(&home), visible);
        assert_eq!(home["TotalRecordCount"], visible.len());
    }
    let all = [&ids[..], &[upstream_hidden]].concat();
    assert_eq!(
        view_ids(&read_views("/UserViews?includeHidden=true").await),
        all
    );
    let page = read_views("/UserViews?StartIndex=2&Limit=1").await;
    assert_eq!(view_ids(&page), &ids[2..3]);
    assert_eq!(page["TotalRecordCount"], visible.len());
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
    assert_eq!(view_ids(&tv_views().await), visible);

    let save = f
        .request(post.clone(), "/Users/Configuration", &f.user, "web")
        .json(&json!({"myMediaExcludes":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(save.status(), StatusCode::NO_CONTENT);
    assert_eq!(view_ids(&read_views("/UserViews").await), all);

    // The already signed-in TV must see the web save on its very next request.
    assert_eq!(view_ids(&tv_views().await), all);

    let denied = f
        .request(post, &configuration, &f.other, "other")
        .json(&json!({"OrderedViews":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(view_ids(&read_views("/UserViews").await), all);

    // Neither saved visibility nor editing can override an administrator's limits.
    let limits = servers
        .iter()
        .map(|s| (s.id, Some([movies_id.clone()].into())))
        .collect();
    f.state
        .virtual_library_service
        .set_library_limits(&f.user.id, &limits)
        .await
        .unwrap();
    for path in ["/UserViews", "/UserViews?IncludeHidden=true"] {
        assert_eq!(view_ids(&read_views(path).await), &ids[1..2]);
    }
}

#[tokio::test]
async fn mixed_home_save_keeps_query_auth_for_the_backend_profile() {
    let f = Fixture::new().await;
    f.healthy().await;
    let backend = &f.upstreams[0];
    Mock::given(method("GET"))
        .and(path("/Users/backend-user-0"))
        .and(query_param("api_key", "backend-token-0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Configuration":{"MyMediaExcludes":["backend-hidden"]}
        })))
        .expect(1)
        .mount(backend)
        .await;
    Mock::given(method("POST"))
        .and(path("/Users/backend-user-0/Configuration"))
        .and(query_param("api_key", "backend-token-0"))
        .and(body_json(
            json!({"MyMediaExcludes":["backend-hidden"],"RememberAudioSelections":true}),
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(backend)
        .await;
    let response = reqwest::Client::new()
        .post(format!("{}/Users/{}/Configuration", f.url, f.user.id))
        .query(&[("api_key", &f.user.fixture_token)])
        .json(&json!({"MyMediaExcludes":[], "RememberAudioSelections":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

/// Two backends that each hide one of their two views on Home.
async fn hiding_backends(second_status: u16) -> Fixture {
    let f = Fixture::new().await;
    f.healthy().await;
    let view = |id: u8, name: &str, kind: &str| {
        json!({"Id": format!("{id:032x}"), "Name": name, "Type": "CollectionFolder",
               "CollectionType": kind})
    };
    let servers = [
        (
            200,
            view(1, "Movies", "movies"),
            view(2, "Playlists", "playlists"),
        ),
        (
            second_status,
            view(3, "TV", "tvshows"),
            view(4, "Collections", "boxsets"),
        ),
    ];
    for (upstream, (status, shown, hidden)) in f.upstreams.iter().zip(servers) {
        let views = |items: &[&Value]| {
            ResponseTemplate::new(status).set_body_json(
                json!({"Items": items, "TotalRecordCount": items.len(), "StartIndex": 0}),
            )
        };
        let all = path_regex("(?i)/(UserViews|Users/[^/]+/Views)$");
        Mock::given(all)
            .and(query_param("IncludeHidden", "true"))
            .respond_with(views(&[&shown, &hidden]))
            .mount(upstream)
            .await;
        Mock::given(path_regex("(?i)/(UserViews|Users/[^/]+/Views)$"))
            .respond_with(views(&[&shown]))
            .with_priority(10)
            .mount(upstream)
            .await;
    }
    Mock::given(method("GET"))
        .and(path_regex("(?i)/Users/(Me|backend-user-0)$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Id":"backend-user-0", "Name":"alice", "ServerId":"one",
            "Policy":{"IsAdministrator":false,"SyncPlayAccess":"None"},
            "Configuration":backend_home()
        })))
        .mount(&f.upstreams[0])
        .await;
    f
}

fn backend_home() -> Value {
    json!({"OrderedViews":[], "MyMediaExcludes":[format!("{:032x}", 2)],
           "SubtitleMode":"Default"})
}

async fn read_json(f: &Fixture, path: &str) -> Value {
    let request = f.request(reqwest::Method::GET, path, &f.user, "web");
    let response = request.send().await.unwrap().error_for_status().unwrap();
    response.json().await.unwrap()
}

#[tokio::test]
async fn saving_another_setting_does_not_change_which_views_home_shows() {
    let f = hiding_backends(200).await;
    let mut forwarded = backend_home();
    forwarded["SubtitleMode"] = "Always".into();
    Mock::given(method("POST"))
        .and(path("/Users/backend-user-0/Configuration"))
        .and(body_json(forwarded))
        .respond_with(ResponseTemplate::new(204))
        .expect(4)
        .mount(&f.upstreams[0])
        .await;
    let ids = async |path: &str| -> Vec<String> {
        let views = read_json(&f, path).await;
        let views = views["Items"].as_array().unwrap().iter();
        views.map(|v| v["Id"].as_str().unwrap().into()).collect()
    };
    let configuration_path = format!("/Users/{}/Configuration", f.user.id);
    let save = async |mut configuration: Value| {
        configuration["SubtitleMode"] = "Always".into();
        let request = f.request(reqwest::Method::POST, &configuration_path, &f.user, "web");
        let response = request.json(&configuration).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    };
    let home = ids("/UserViews").await;
    let all = ids("/UserViews?IncludeHidden=true").await;
    assert_eq!((home.len(), all.len()), (2, 4));

    // The boxes in the Home settings match what Home shows, on every backend.
    let mut shown = read_json(&f, "/Users/Me").await["Configuration"].take();
    let excludes = shown["MyMediaExcludes"].as_array().unwrap();
    assert_eq!(excludes.len(), 2);
    for id in &all {
        assert_eq!(excludes.contains(&json!(id)), !home.contains(id));
    }

    // Neither the profile nor the sign-in's copy of it is a choice of views.
    for configuration in [shown.clone(), backend_home()] {
        save(configuration).await;
        let libraries = &f.state.virtual_library_service;
        let saved = libraries.view_preferences(&f.user.id).await.unwrap();
        assert!(saved.is_none());
        assert_eq!(ids("/UserViews").await, home);
    }

    // A new order alone keeps them hidden. Then the backend's own list is a choice.
    let reversed = |ids: &[String]| ids.iter().rev().cloned().collect::<Vec<_>>();
    shown["OrderedViews"] = json!(reversed(&all));
    save(shown.clone()).await;
    let reordered = ids("/UserViews").await;
    assert_eq!(reordered.len(), 2);
    assert_eq!(reordered, reversed(&home));
    shown["MyMediaExcludes"] = backend_home()["MyMediaExcludes"].take();
    save(shown).await;
    assert_eq!(ids("/UserViews").await, reversed(&all));
}

#[tokio::test]
async fn views_of_a_failing_server_do_not_look_hidden() {
    let f = hiding_backends(503).await;
    let profile = read_json(&f, "/Users/Me").await;
    assert_eq!(profile["Configuration"], backend_home());
}
