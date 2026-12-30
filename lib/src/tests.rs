use super::*;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

async fn spawn_mock_ma(
    handler: impl Fn(String, Value, String) -> (StatusCode, Value) + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<(String, String, Value)>>>) {
    let log = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));
    let log_cb = log.clone();
    let handler = Arc::new(handler);
    let app = Router::new().route(
        "/api",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let log_cb = log_cb.clone();
            let handler = handler.clone();
            async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let cmd = body["command"].as_str().unwrap_or("").to_owned();
                let args = body["args"].clone();
                log_cb.lock().unwrap().push((auth.clone(), cmd.clone(), args.clone()));
                let (status, resp) = handler(cmd, args, auth);
                (status, Json(resp))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), log)
}

#[test]
fn url_and_uri_validation() {
    assert_eq!(
        normalize_ma_url("http://192.0.2.10:8095/").unwrap(),
        "http://192.0.2.10:8095"
    );
    assert_eq!(
        normalize_ma_url("https://ma.local/room@home/").unwrap(),
        "https://ma.local/room@home"
    );
    assert_eq!(
        normalize_ma_url("http://[::1]:8095/").unwrap(),
        "http://[::1]:8095"
    );
    assert!(normalize_ma_url("ftp://192.168.1.2:8095").is_err());
    assert!(normalize_ma_url("http://user:pass@192.168.1.2:8095").is_err());
    assert!(normalize_ma_url("http://192.168.1.2:abc").is_err());
    assert!(normalize_ma_url("http://192.168.1.2:0").is_err());
    assert!(normalize_ma_url("http://192.168.1.2:8095?x=1").is_err());
    assert!(is_safe_ma_uri("library://track/42"));
    assert!(is_safe_ma_uri("spotify://track/abc123"));
    assert!(!is_safe_ma_uri("javascript:alert(1)"));
    assert!(!is_safe_ma_uri("file:///etc/passwd"));
    assert!(!is_safe_ma_uri("FILE:///etc/passwd"));
    assert!(!is_safe_ma_uri("library://track/1\nfoo"));
    assert!(ma::is_safe_id("ma_player_1:2"));
    assert!(!ma::is_safe_id("bad/../id"));
    assert!(!ma::is_safe_id("bad id"));
    assert!(!ma::is_safe_id("bad?id=1"));
}

#[test]
fn profile_tokens_parse_lines_and_json() {
    let m1 = parse_profile_tokens("# comment\np1=tok_one\np1e4c1374: tok_two\ninvalidline\n");
    assert_eq!(m1.get("p1").map(String::as_str), Some("tok_one"));
    assert_eq!(m1.get("p1e4c1374").map(String::as_str), Some("tok_two"));
    assert_eq!(m1.len(), 2);

    let m2 = parse_profile_tokens(r#"{"p1":"secret1","p2":"bad token"}"#);
    assert_eq!(m2.get("p1").map(String::as_str), Some("secret1"));
    assert!(!m2.contains_key("p2"));
}

#[test]
fn token_resolution_falls_back_to_default() {
    let mut settings = Map::new();
    settings.insert("ma_token".into(), json!("shared_tok"));
    settings.insert("profile_tokens".into(), json!("p_vit=vit_tok"));
    let cfg = Config::from_settings(&settings);
    assert_eq!(
        cfg.token_for_profile(Some("p_vit")),
        Some(("vit_tok".into(), true))
    );
    assert_eq!(
        cfg.token_for_profile(Some("p_other")),
        Some(("shared_tok".into(), false))
    );
    assert_eq!(
        cfg.token_for_profile(None),
        Some(("shared_tok".into(), false))
    );
}

#[test]
fn tools_schema_is_flat_and_avoids_core_names() {
    let plugin = MusicAssistantPlugin::new(&Map::new());
    let tools = plugin.tools();
    let forbidden = [
        "smart_home",
        "play_music",
        "music_control",
        "alice_command",
        "recall_conversation",
        "edit_memory",
        "switch_profile",
        "review_current_wake",
        "home_assistant",
        "xiaomi_home",
        "smart_life",
    ];
    assert!(tools.len() >= 10);
    for t in &tools {
        assert_eq!(t["type"], "function");
        assert!(t.get("function").is_none(), "nested function key forbidden");
        let name = t["name"].as_str().unwrap();
        assert!(!forbidden.contains(&name), "forbidden tool name {name}");
        assert!(t["parameters"].is_object());
    }
}

#[tokio::test]
async fn wave_uses_active_profile_token_and_radio_mode() {
    let (url, log) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "players/all" => json!([{"player_id": "p_room", "name": "Комната", "available": true}]),
            "music/tracks/library_items" => json!({
                "items": [
                    {"uri": "library://track/1", "name": "One", "favorite": true},
                    {"uri": "library://track/2", "name": "Ignored", "favorite": false}
                ]
            }),
            "player_queues/play_media" => json!({"ok": true}),
            _ => json!({}),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("shared"));
    settings.insert("profile_tokens".into(), json!("p1e4c1374=vit_secret"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, temp_dir("wave-profile"));
    plugin.on_event(&json!({"type": "turn", "profile": "p1e4c1374"}));

    let reply = plugin.call_tool("ma_wave", &json!({})).await.unwrap();
    assert!(reply.contains("избранному"));

    let calls = log.lock().unwrap();
    assert!(calls.iter().all(|(auth, _, _)| auth == "Bearer vit_secret"));
    let play_call = calls.iter().find(|(_, cmd, _)| cmd == "player_queues/play_media").unwrap();
    assert_eq!(play_call.2["radio_mode"], false);
    assert_eq!(
        play_call.2["media"],
        json!(["radio_playlist://playlist/library://track/1"])
    );
}

#[test]
fn to_radio_playlist_uri_wraps_and_preserves() {
    assert_eq!(
        ma::to_radio_playlist_uri("library://track/42").as_deref(),
        Some("radio_playlist://playlist/library://track/42")
    );
    assert_eq!(
        ma::to_radio_playlist_uri("radio_playlist://playlist/library://track/42").as_deref(),
        Some("radio_playlist://playlist/library://track/42")
    );
    assert_eq!(ma::to_radio_playlist_uri("javascript:alert(1)"), None);
    assert_eq!(ma::to_radio_playlist_uri(""), None);
}

#[tokio::test]
async fn wave_skips_shared_yandex_my_wave_for_personal_user() {
    let (url, log) = spawn_mock_ma(|cmd, args, _auth| {
        let result = match cmd.as_str() {
            "players/all" => json!([{"player_id": "p_room", "name": "Комната", "available": true}]),
            "music/playlists/library_items" => json!([
                {
                    "item_id": "9",
                    "name": "My Wave",
                    "uri": "library://playlist/9",
                    "provider": "library",
                    "provider_mappings": [
                        {"provider_domain": "yandex_music", "provider_instance": "yandex_music--abc", "item_id": "my_wave"}
                    ]
                }
            ]),
            "music/tracks/library_items" if args.get("favorite") == Some(&json!(true)) => json!({
                "items": [{"uri": "library://track/55", "name": "Fav", "favorite": true}]
            }),
            "player_queues/play_media" => json!({"ok": true}),
            _ => json!({}),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("shared"));
    settings.insert("profile_tokens".into(), json!("p_vit=vit_secret"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, temp_dir("wave-skip-ym"));

    // Personal user: must skip shared Yandex My Wave and seed radio_playlist:// from own favorites.
    plugin.on_event(&json!({"type": "turn", "profile": "p_vit"}));
    let reply = plugin.call_tool("ma_wave", &json!({})).await.unwrap();
    assert!(reply.contains("избранному"));
    {
        let calls = log.lock().unwrap();
        let play_call = calls
            .iter()
            .rev()
            .find(|(_, cmd, _)| cmd == "player_queues/play_media")
            .unwrap();
        assert_eq!(play_call.2["radio_mode"], false);
        assert_eq!(
            play_call.2["media"],
            json!(["radio_playlist://playlist/library://track/55"])
        );
    }

    // Shared fallback profile: still allowed to use the shared Yandex My Wave playlist.
    plugin.on_event(&json!({"type": "turn", "profile": "p_unknown"}));
    let reply2 = plugin.call_tool("ma_wave", &json!({})).await.unwrap();
    assert!(reply2.contains("My Wave"));
    {
        let calls = log.lock().unwrap();
        let play_call = calls
            .iter()
            .rev()
            .find(|(_, cmd, _)| cmd == "player_queues/play_media")
            .unwrap();
        assert_eq!(play_call.2["media"], json!(["library://playlist/9"]));
    }
}

#[tokio::test]
async fn like_and_dislike_use_set_item_and_dislike_skips_next() {
    let (url, log) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "players/all" => json!([{"player_id": "p1", "name": "Кухня", "available": true}]),
            "player_queues/get_active_queue" => json!({
                "current_item": {
                    "media_item": {"uri": "library://track/12", "name": "Трек 12", "media_type": "track", "provider": "library", "item_id": "12"}
                }
            }),
            "music/favorites/set_item" => json!({"ok": true}),
            "player_queues/next" => json!({"ok": true}),
            _ => json!({}),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("tok"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, temp_dir("like-dislike"));

    let like_msg = plugin.call_tool("ma_like", &json!({})).await.unwrap();
    assert!(like_msg.contains("избранное"));
    {
        let calls = log.lock().unwrap();
        let fav = calls
            .iter()
            .rev()
            .find(|(_, cmd, _)| cmd == "music/favorites/set_item")
            .unwrap();
        assert_eq!(fav.2["item"], json!("library://track/12"));
        assert_eq!(fav.2["favorite"], json!(true));
    }

    let dislike_msg = plugin.handle_command("ма дизлайк").await.unwrap();
    assert!(dislike_msg.contains("дизлайк"));
    assert!(dislike_msg.contains("дальше"));
    let dislike_plain = plugin.handle_command("поставь дизлайк").await.unwrap();
    assert!(dislike_plain.contains("дизлайк"));
    assert!(dislike_plain.contains("дальше"));
    let dislike_garbled = plugin.handle_command("жариш дизлайк").await.unwrap();
    assert!(dislike_garbled.contains("дизлайк"));
    assert!(dislike_garbled.contains("дальше"));
    {
        let calls = log.lock().unwrap();
        let fav = calls
            .iter()
            .rev()
            .find(|(_, cmd, _)| cmd == "music/favorites/set_item")
            .unwrap();
        assert_eq!(fav.2["item"], json!("library://track/12"));
        assert_eq!(fav.2["favorite"], json!(false));
        assert!(calls.iter().any(|(_, cmd, _)| cmd == "player_queues/next"));
    }

    log.lock().unwrap().clear();
    let no_skip_msg = plugin
        .call_tool("ma_dislike", &json!({"skip": false}))
        .await
        .unwrap();
    assert!(no_skip_msg.contains("дизлайк"));
    assert!(!no_skip_msg.contains("дальше"));
    {
        let calls = log.lock().unwrap();
        assert!(!calls.iter().any(|(_, cmd, _)| cmd == "player_queues/next"));
    }
}

#[tokio::test]
async fn set_favorite_adds_non_library_uri_before_disliking() {
    let (url, log) = spawn_mock_ma(|cmd, args, _auth| match cmd.as_str() {
        "music/library/add_item" => {
            assert_eq!(args["item"], "yandex_music--demo://track/123");
            (
                StatusCode::OK,
                json!({"result": {"uri": "library://track/999", "media_type": "track", "item_id": "999"}}),
            )
        }
        "music/favorites/set_item" => {
            assert_eq!(args["item"], "library://track/999");
            assert_eq!(args["favorite"], false);
            (StatusCode::OK, json!({"result": true}))
        }
        _ => (StatusCode::OK, json!({"result": {}})),
    })
    .await;
    let client = ma::MaClient::new();
    client
        .set_favorite(&url, "tok", "yandex_music--demo://track/123", Some(false))
        .await
        .unwrap();
    let calls = log.lock().unwrap();
    let cmds: Vec<&str> = calls.iter().map(|(_, c, _)| c.as_str()).collect();
    assert_eq!(cmds, vec!["music/library/add_item", "music/favorites/set_item"]);
}

#[tokio::test]
async fn music_rpc_search_returns_flat_media_items_with_ids() {
    let (url, _log) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "music/search" => json!({
                "tracks": [{
                    "uri": "library://track/77",
                    "name": "Перемен",
                    "duration": 295,
                    "artists": [{"name": "Кино"}],
                    "metadata": {"images": [{"remotely_accessible": true, "path": "https://img.example/kino.jpg"}]}
                }]
            }),
            _ => json!([]),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("tok-shared"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, temp_dir("rpc-search"));
    let res = plugin
        .handle_music_rpc(&json!({"op": "search", "args": {"q": "Кино - перемен"}}))
        .await
        .unwrap();
    let items = res["value"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["ID"], "library://track/77");
    assert_eq!(items[0]["Title"], "Перемен");
    assert_eq!(items[0]["Author"], "Кино");
    assert_eq!(items[0]["Art"], "https://img.example/kino.jpg");
    assert_eq!(items[0]["kind"], "track");
}

#[tokio::test]
async fn music_rpc_radio_and_related_work() {
    let (url, log) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "players/all" => json!([{"player_id": "p1", "name": "Кухня", "available": true}]),
            "player_queues/get_active_queue" => json!({
                "state": "playing",
                "current_item": {
                    "media_item": {"uri": "library://track/42", "name": "Трек 42", "media_type": "track", "provider": "library", "item_id": "42"}
                }
            }),
            "player_queues/autoplay" => json!({"ok": true}),
            "player_queues/play_media" => json!({"ok": true}),
            _ => json!({}),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("tok"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, temp_dir("rpc-radio-related"));

    // "radio" toggles queue autoplay via MA 2.11+ player_queues/autoplay.
    let r = plugin
        .handle_music_rpc(&json!({"op": "radio", "args": {"on": true}}))
        .await
        .unwrap();
    assert!(r["value"].as_str().unwrap().contains("Включил"));
    {
        let calls = log.lock().unwrap();
        let ap = calls
            .iter()
            .find(|(_, cmd, _)| cmd == "player_queues/autoplay")
            .unwrap();
        assert_eq!(ap.2["queue_id"], json!("p1"));
        assert_eq!(ap.2["autoplay_enabled"], json!(true));
    }

    // "related" starts a dynamic radio_playlist:// mix seeded by the current track.
    log.lock().unwrap().clear();
    let rel = plugin
        .handle_music_rpc(&json!({"op": "related", "args": {"play": true}}))
        .await
        .unwrap();
    assert!(rel["value"].as_str().unwrap().contains("Трек 42"));
    {
        let calls = log.lock().unwrap();
        let pm = calls
            .iter()
            .find(|(_, cmd, _)| cmd == "player_queues/play_media")
            .unwrap();
        assert_eq!(pm.2["radio_mode"], json!(false));
        assert_eq!(
            pm.2["media"],
            json!(["radio_playlist://playlist/library://track/42"])
        );
    }
}

#[tokio::test]
async fn music_rpc_snapshot_includes_queue_and_like_state() {
    let (url, log) = spawn_mock_ma(|cmd, args, _auth| {
        let result = match cmd.as_str() {
            "players/all" => json!([{"player_id": "p1", "name": "Кухня", "available": true}]),
            "player_queues/get_active_queue" => json!({
                "queue_id": "q1",
                "current_index": 2,
                "state": "playing",
                "elapsed_time": 12.0,
                "current_item": {
                    "queue_item_id": "qi-cur",
                    "duration": 200.0,
                    "media_item": {
                        "uri": "library://track/10",
                        "name": "Текущий",
                        "favorite": true,
                        "artists": [{"name": "Артист 1"}]
                    }
                }
            }),
            "player_queues/items" => {
                assert_eq!(args["queue_id"], json!("q1"));
                assert_eq!(args["offset"], json!(3));
                json!([
                    {
                        "queue_item_id": "qi-1",
                        "duration": 180.0,
                        "media_item": {
                            "uri": "library://track/11",
                            "name": "Следующий 1",
                            "artists": [{"name": "Артист 2"}]
                        }
                    },
                    {
                        "queue_item_id": "qi-2",
                        "media_item": {
                            "uri": "library://track/12",
                            "name": "Следующий 2"
                        }
                    }
                ])
            }
            "music/favorites/set_item" => json!({"ok": true}),
            "player_queues/play_index" => json!({"ok": true}),
            "player_queues/delete_item" => json!({"ok": true}),
            "player_queues/play_media" => json!({"ok": true}),
            _ => json!({}),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("tok"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, temp_dir("rpc-queue-like"));

    let snap = plugin
        .handle_music_rpc(&json!({"op": "snapshot"}))
        .await
        .unwrap();
    let v = &snap["value"];
    assert_eq!(v["can_like"], json!(true));
    assert_eq!(v["can_reorder"], json!(true));
    assert_eq!(v["liked"], json!(true));
    assert_eq!(v["liked_ids"], json!(["library://track/10"]));
    assert_eq!(v["queue"], json!(2));
    assert_eq!(v["next"][0]["ID"], json!("library://track/11"));
    assert_eq!(v["next"][0]["Title"], json!("Следующий 1"));
    assert_eq!(v["next"][0]["Author"], json!("Артист 2"));
    assert_eq!(v["next"][1]["ID"], json!("library://track/12"));

    // Heart toggle off clears state (favorite: null), not dislike (false).
    let unlike = plugin
        .handle_music_rpc(&json!({"op": "like", "args": {"liked": false}}))
        .await
        .unwrap();
    assert_eq!(unlike["liked"], json!(false));
    {
        let calls = log.lock().unwrap();
        let fav = calls
            .iter()
            .rev()
            .find(|(_, cmd, _)| cmd == "music/favorites/set_item")
            .unwrap();
        assert_eq!(fav.2["favorite"], Value::Null);
    }

    // queue_play offsets relative to current_index (2 + 1 + 1 = 4).
    let _ = plugin
        .handle_music_rpc(&json!({"op": "queue_play", "args": {"index": 1}}))
        .await
        .unwrap();
    {
        let calls = log.lock().unwrap();
        let pi = calls
            .iter()
            .rev()
            .find(|(_, cmd, _)| cmd == "player_queues/play_index")
            .unwrap();
        assert_eq!(pi.2["queue_id"], json!("q1"));
        assert_eq!(pi.2["index"], json!(4));
    }

    // unqueue removes relative index from the queue via player_queues/delete_item (2 + 1 + 0 = 3).
    let _ = plugin
        .handle_music_rpc(&json!({"op": "unqueue", "args": {"index": 0}}))
        .await
        .unwrap();
    {
        let calls = log.lock().unwrap();
        let di = calls
            .iter()
            .rev()
            .find(|(_, cmd, _)| cmd == "player_queues/delete_item")
            .unwrap();
        assert_eq!(di.2["queue_id"], json!("q1"));
        assert_eq!(di.2["item_id_or_index"], json!(3));
    }

    // play_id plays a clicked track URI directly.
    let _ = plugin
        .handle_music_rpc(&json!({"op": "play_id", "args": {"query": "library://track/11"}}))
        .await
        .unwrap();
    {
        let calls = log.lock().unwrap();
        let pm = calls
            .iter()
            .rev()
            .find(|(_, cmd, _)| cmd == "player_queues/play_media")
            .unwrap();
        assert_eq!(pm.2["media"], json!(["library://track/11"]));
    }
}

#[tokio::test]
async fn music_rpc_pause_and_resume_ack_immediately_for_voice() {
    let (url, _log) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "players/all" => json!([{"player_id": "p1", "name": "Кухня", "available": true}]),
            // Simulate MA transiently still reporting "playing" right after players/cmd/pause.
            "player_queues/get_active_queue" => json!({
                "queue_id": "q1",
                "current_index": 0,
                "state": "playing",
                "current_item": {
                    "media_item": {"uri": "library://track/20", "name": "Песня 20"}
                }
            }),
            "players/cmd/pause" | "players/cmd/play" => json!({"ok": true}),
            _ => json!({}),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("tok"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, temp_dir("rpc-pause-ack"));

    let _ = plugin.handle_music_rpc(&json!({"op": "snapshot"})).await.unwrap();
    let paused = plugin.handle_music_rpc(&json!({"op": "pause"})).await.unwrap();
    assert_eq!(paused["state"]["playing"], json!(false));
    assert_eq!(paused["state"]["paused"], json!(true));
    assert_eq!(paused["state"]["cur"]["ID"], json!("library://track/20"));

    let resumed = plugin.handle_music_rpc(&json!({"op": "resume"})).await.unwrap();
    assert_eq!(resumed["state"]["playing"], json!(true));
    assert_eq!(resumed["state"]["paused"], json!(false));
}

#[tokio::test]
async fn personal_token_401_does_not_fallback_or_leak() {
    let (url, log) = spawn_mock_ma(|_cmd, _args, auth| {
        if auth == "Bearer bad_personal" {
            return (StatusCode::UNAUTHORIZED, json!({"error": "unauthorized"}));
        }
        (StatusCode::OK, json!({"result": []}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("shared_secret"));
    settings.insert("profile_tokens".into(), json!("p_bad=bad_personal"));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, temp_dir("personal-401"));
    plugin.on_event(&json!({"profile": "p_bad"}));

    let err = plugin.call_tool("ma_playlists", &json!({})).await.unwrap_err();
    assert!(!err.contains("bad_personal"));
    assert!(!err.contains("shared_secret"));
    assert!(err.contains("персональный токен"));
    assert_eq!(log.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn playlist_add_deduplicates_and_remove_uses_descending_positions() {
    let (url, log) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "players/all" => json!([{"player_id": "pl1", "name": "Зал", "available": true}]),
            "player_queues/get_active_queue" => json!({
                "current_item": {
                    "media_item": {"uri": "library://track/77", "name": "Песня", "media_type": "track", "provider": "library", "item_id": "77"}
                }
            }),
            "music/playlists/library_items" => json!([{"item_id": "10", "name": "Спорт"}]),
            "music/playlists/playlist_tracks" => json!([
                {"uri": "library://track/77", "position": 1},
                {"uri": "library://track/99", "position": 2},
                {"uri": "library://track/77", "position": 5}
            ]),
            "music/playlists/remove_playlist_tracks" => json!({"ok": true}),
            _ => json!({}),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("tok"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, temp_dir("playlist-add-rem"));

    let add_msg = plugin
        .call_tool("ma_playlist_add", &json!({"playlist": "Спорт"}))
        .await
        .unwrap();
    assert!(add_msg.contains("уже есть"));

    let rem_msg = plugin
        .call_tool("ma_playlist_remove", &json!({"playlist": "Спорт"}))
        .await
        .unwrap();
    assert!(rem_msg.contains("Убрал"));

    let calls = log.lock().unwrap();
    let rem_call = calls
        .iter()
        .find(|(_, cmd, _)| cmd == "music/playlists/remove_playlist_tracks")
        .unwrap();
    assert_eq!(rem_call.2["positions_to_remove"], json!([5, 1]));
}

#[tokio::test]
async fn personal_token_401_on_players_reports_personal_error_and_redacts_details() {
    let (url, _log) = spawn_mock_ma(|cmd, _args, auth| {
        if cmd == "players/all" && auth == "Bearer secret_user_tok" {
            return (
                StatusCode::OK,
                json!({"error_code": "1", "details": "denied for secret_user_tok"}),
            );
        }
        (StatusCode::OK, json!({"result": []}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("shared_tok"));
    settings.insert("profile_tokens".into(), json!("p_u=secret_user_tok"));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, temp_dir("redact-details"));
    plugin.on_event(&json!({"profile": "p_u"}));
    let err = plugin.call_tool("ma_wave", &json!({})).await.unwrap_err();
    assert!(!err.contains("secret_user_tok"));
    assert!(err.contains("[redacted]"));
}

#[tokio::test]
async fn wave_falls_back_to_recent_and_settings_clamp_seed_limit() {
    let (url, _log) = spawn_mock_ma(|cmd, args, _auth| {
        let result = match cmd.as_str() {
            "players/all" => json!([{"player_id": "pl1", "name": "Кухня", "available": true}]),
            "music/tracks/library_items" if args.get("favorite") == Some(&json!(true)) => json!([]),
            "music/tracks/library_items" => json!([{"uri": "library://track/9", "name": "Recent"}]),
            "player_queues/play_media" => json!({"ok": true}),
            _ => json!({}),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("tok"));
    settings.insert("wave_seed_limit".into(), json!(-5));
    settings.insert("sendspin_enabled".into(), json!(false));
    let cfg = Config::from_settings(&settings);
    assert_eq!(cfg.wave_seed_limit, 5);
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, temp_dir("wave-recent"));
    let msg = plugin.call_tool("ma_wave", &json!({})).await.unwrap();
    assert!(msg.contains("последним трекам"));
}

#[tokio::test]
async fn personal_token_401_on_players_reports_personal_message() {
    let (url, _log) = spawn_mock_ma(|_cmd, _args, _auth| {
        (StatusCode::FORBIDDEN, json!({"error": "forbidden"}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("shared_tok"));
    settings.insert("profile_tokens".into(), json!("p_v=priv_tok"));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, temp_dir("personal-403"));
    plugin.on_event(&json!({"profile": "p_v"}));
    let err = plugin.call_tool("ma_control", &json!({"action": "pause"})).await.unwrap_err();
    assert!(err.contains("персональный токен"));
    assert!(!err.contains("priv_tok"));
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "yj-ma-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(unix)]
fn file_mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn panel_select_player_prompts_and_persists_state() {
    let dir = temp_dir("select-player");
    let (url, _log) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "players/all" => json!([
                {"player_id": "kitchen_1", "display_name": "Кухня", "available": true},
                {"player_id": "hall_1", "name": "Зал", "available": false}
            ]),
            _ => json!({}),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("shared_tok"));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, dir.clone());

    let resp = plugin
        .handle_panel_action(&json!({"action": "select-player", "step": "", "value": ""}))
        .await
        .unwrap();
    let prompt = &resp["prompt"];
    assert_eq!(prompt["step"], "pick");
    assert_eq!(prompt["type"], "select");
    let opts = prompt["options"].as_array().unwrap();
    assert_eq!(opts[0]["value"], "__local__");
    assert!(opts[0]["label"].as_str().unwrap().contains("Sendspin"));
    assert_eq!(opts[1]["value"], "kitchen_1");
    assert_eq!(opts[2]["value"], "hall_1");
    assert!(opts[2]["label"].as_str().unwrap().contains("недоступен"));

    let pick = plugin
        .handle_panel_action(&json!({"action": "select-player", "step": "pick", "value": "kitchen_1"}))
        .await
        .unwrap();
    assert!(pick["message"].as_str().unwrap().contains("Кухня"));
    let state_path = dir.join("state.json");
    let state = load_state(&state_path);
    assert_eq!(state.selected_player_id, "kitchen_1");
    assert_eq!(state.selected_player_name, "Кухня");
    assert_eq!(state.player_mode, "ma_player");
    #[cfg(unix)]
    assert_eq!(file_mode(&state_path), 0o600);

    let local = plugin
        .handle_panel_action(&json!({"action": "select-player", "step": "pick", "value": "__local__"}))
        .await
        .unwrap();
    assert!(local["message"].as_str().unwrap().contains("Sendspin"));
    assert_eq!(load_state(&state_path).player_mode, "local_sendspin");

    // resolve_player must honor saved selected_player_id from state.json
    plugin
        .handle_panel_action(&json!({"action": "select-player", "step": "pick", "value": "hall_1"}))
        .await
        .unwrap();
    let (pid, qid) = plugin
        .resolve_player(&url, "shared_tok", false, &plugin.current_config(), None)
        .await
        .unwrap();
    assert_eq!(pid, "hall_1");
    assert_eq!(qid, "hall_1");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn panel_bind_list_unbind_and_secret_handling() {
    let dir = temp_dir("bind-user");
    let secret = "ma_secret_llat_value_12345";
    let (url, log) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "auth/users" => json!([
                {"display_name": "Пользователь 1", "username": "user1"},
                {"name": "Пользователь 2"}
            ]),
            _ => json!({}),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("shared_tok"));
    settings.insert("profile_tokens".into(), json!("p_settings=old_secret"));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, dir.clone());
    plugin.on_event(&json!({
        "type": "dialog.speaker",
        "profile": "p1",
        "speaker": {"id": "p_seen", "name": "Seen", "confident": true}
    }));

    let seen_after_event = load_state(&dir.join("state.json"));
    assert!(seen_after_event.seen_profiles.contains("p_seen"));

    // Step 1: select prompt lists seen + settings + custom, with MA auth/users hint
    let step1 = plugin
        .handle_panel_action(&json!({"action": "bind-user", "step": "", "value": ""}))
        .await
        .unwrap();
    let prompt = &step1["prompt"];
    assert_eq!(prompt["step"], "pick-profile");
    assert_eq!(prompt["type"], "select");
    assert!(prompt["label"].as_str().unwrap().contains("Пользователь 1"));
    let values: Vec<&str> = prompt["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["value"].as_str().unwrap())
        .collect();
    assert!(values.contains(&"p_seen"));
    assert!(values.contains(&"p_settings"));
    assert!(values.contains(&"__custom__"));

    // Step 2: pick __custom__ -> text prompt
    let step2 = plugin
        .handle_panel_action(&json!({"action": "bind-user", "step": "pick-profile", "value": "__custom__"}))
        .await
        .unwrap();
    assert_eq!(step2["prompt"]["step"], "custom-profile");
    assert_eq!(step2["prompt"]["type"], "text");

    // Step 3: custom profile validation and transition to password prompt
    let bad = plugin
        .handle_panel_action(&json!({"action": "bind-user", "step": "custom-profile", "value": "bad/id"}))
        .await
        .unwrap();
    assert!(bad.get("prompt").is_none());
    assert!(bad["message"].as_str().unwrap().contains("Некорректный"));

    let step3 = plugin
        .handle_panel_action(&json!({"action": "bind-user", "step": "custom-profile", "value": "p_new"}))
        .await
        .unwrap();
    assert_eq!(step3["prompt"]["step"], "enter-token");
    assert_eq!(step3["prompt"]["type"], "password");

    // Step 4: invalid token keeps pending and re-prompts without leaking value
    let invalid_tok = plugin
        .handle_panel_action(&json!({"action": "bind-user", "step": "enter-token", "value": "has space"}))
        .await
        .unwrap();
    assert_eq!(invalid_tok["prompt"]["step"], "enter-token");
    assert!(!invalid_tok.to_string().contains("has space"));

    // Step 5: valid token saves to profile_tokens.json (0600), response never leaks token
    let saved = plugin
        .handle_panel_action(&json!({"action": "bind-user", "step": "enter-token", "value": secret}))
        .await
        .unwrap();
    assert!(!saved.to_string().contains(secret));
    assert!(saved["message"].as_str().unwrap().contains("p_new"));
    let tokens_path = dir.join("profile_tokens.json");
    #[cfg(unix)]
    assert_eq!(file_mode(&tokens_path), 0o600);
    let stored = load_profile_tokens(&tokens_path);
    assert_eq!(stored.get("p_new").map(String::as_str), Some(secret));

    // list-bindings lists profile IDs without tokens
    let listed = plugin
        .handle_panel_action(&json!({"action": "list-bindings", "step": "", "value": ""}))
        .await
        .unwrap();
    let msg = listed["message"].as_str().unwrap();
    assert!(msg.contains("p_new"));
    assert!(msg.contains("p_settings"));
    assert!(!msg.contains(secret));
    assert!(!msg.contains("old_secret"));

    // unbind-user prompts select without token values and removes from profile_tokens.json
    let unbind_prompt = plugin
        .handle_panel_action(&json!({"action": "unbind-user", "step": "", "value": ""}))
        .await
        .unwrap();
    assert_eq!(unbind_prompt["prompt"]["step"], "pick");
    assert_eq!(unbind_prompt["prompt"]["type"], "select");
    assert!(!unbind_prompt.to_string().contains(secret));

    let removed = plugin
        .handle_panel_action(&json!({"action": "unbind-user", "step": "pick", "value": "p_new"}))
        .await
        .unwrap();
    assert!(removed["message"].as_str().unwrap().contains("Удалил"));
    assert!(!load_profile_tokens(&tokens_path).contains_key("p_new"));

    // Settings-defined binding cannot be removed from disk; message instructs user
    let settings_only = plugin
        .handle_panel_action(&json!({"action": "unbind-user", "step": "pick", "value": "p_settings"}))
        .await
        .unwrap();
    assert!(settings_only["message"].as_str().unwrap().contains("настройках"));

    let _ = log;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn profile_tokens_file_overrides_settings_and_token_never_leaks() {
    let dir = temp_dir("tokens-priority");
    let file_tok = "file_secret_token_999";
    let settings_tok = "settings_secret_token_111";
    std::fs::write(
        dir.join("profile_tokens.json"),
        json!({"p_vit": file_tok, "p_file_only": "other_secret_222"}).to_string(),
    )
    .unwrap();
    let (url, log) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "players/all" => json!([{"player_id": "pl1", "name": "Комната", "available": true}]),
            "music/playlists/library_items" => json!([]),
            _ => json!({}),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("shared_tok"));
    settings.insert(
        "profile_tokens".into(),
        json!(format!("p_vit={settings_tok}\np_settings_only=settings_only_tok")),
    );
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, dir.clone());
    plugin.on_event(&json!({"profile": "p_vit"}));
    let _ = plugin.call_tool("ma_players", &json!({})).await.unwrap();
    {
        let calls = log.lock().unwrap();
        assert_eq!(calls.last().unwrap().0, format!("Bearer {file_tok}"));
    }

    // File-only profile works with file token
    plugin.on_event(&json!({"profile": "p_file_only"}));
    let _ = plugin.call_tool("ma_players", &json!({})).await.unwrap();
    {
        let calls = log.lock().unwrap();
        assert_eq!(calls.last().unwrap().0, "Bearer other_secret_222");
    }

    // Backward compatibility: settings-only profile still works
    plugin.on_event(&json!({"profile": "p_settings_only"}));
    let _ = plugin.call_tool("ma_players", &json!({})).await.unwrap();
    {
        let calls = log.lock().unwrap();
        assert_eq!(calls.last().unwrap().0, "Bearer settings_only_tok");
    }

    // Password prompt label must not leak any stored secret
    plugin.on_event(&json!({"profile": "p_vit"}));
    let step = plugin
        .handle_panel_action(&json!({"action": "bind-user", "step": "pick-profile", "value": "p_vit"}))
        .await
        .unwrap();
    let step_text = step.to_string();
    assert!(!step_text.contains(file_tok));
    assert!(!step_text.contains(settings_tok));
    assert!(!step_text.contains("shared_tok"));
    assert_eq!(step["prompt"]["step"], "enter-token");
    assert_eq!(step["prompt"]["type"], "password");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn discovers_profiles_and_voiceprint_names_from_jarvis_root() {
    let root = temp_dir("discover-profiles");
    let data_dir = root.join("plugins").join("music-assistant").join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(
        root.join("settings.json"),
        r#"{"profiles":[{"id":"p1","name":"Джарвис"},{"id":"p2","name":"Ученый"}],"gemini_key":"secret"}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("voiceprints.json"),
        r#"[{"id":"v1","name":"Пользователь 1","profile_id":"p2","embeddings":[[0.1,0.2]]}]"#,
    )
    .unwrap();
    let found = storage::discover_jarvis_profiles(&data_dir);
    assert_eq!(found.get("p1").map(String::as_str), Some("Джарвис (p1)"));
    assert_eq!(
        found.get("p2").map(String::as_str),
        Some("Пользователь 1 — Ученый (p2)")
    );
    assert!(!found.values().any(|v| v.contains("secret")));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn speaker_event_switches_token_and_bind_lists_voiceprint_people() {
    let root = temp_dir("speaker-event");
    let data_dir = root.join("plugins").join("music-assistant").join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(
        root.join("voiceprints.json"),
        r#"[{"id":"vp001a2b","name":"Пользователь 1","profile_id":"","embeddings":[[0.1]]}]"#,
    )
    .unwrap();
    let (url, log) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "music/playlists/library_items" => json!([]),
            "auth/users" => json!([]),
            _ => json!([]),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("shared_tok"));
    settings.insert("profile_tokens".into(), json!("vp001a2b=vit_tok"));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, data_dir);

    // bind-user must list biometry person "Пользователь 1" (value = voiceprint id), NOT assistant personas.
    let step = plugin
        .handle_panel_action(&json!({"action": "bind-user", "step": "", "value": ""}))
        .await
        .unwrap();
    let opts = step["prompt"]["options"].as_array().unwrap();
    assert!(opts.iter().any(|o| o["value"] == "vp001a2b" && o["label"].as_str().unwrap().contains("Пользователь 1")));

    // Confident speaker event switches token even when assistant profile stays p1.
    plugin.on_event(&json!({
        "type": "dialog.speaker",
        "profile": "p1",
        "speaker": {"id": "vp001a2b", "name": "Пользователь 1", "confident": true, "score": 0.78}
    }));
    let _ = plugin.call_tool("ma_playlists", &json!({})).await.unwrap();
    assert_eq!(log.lock().unwrap().last().unwrap().0, "Bearer vit_tok");

    // Unconfident / null speaker resets back to shared token so personal token never leaks across users.
    plugin.on_event(&json!({
        "type": "dialog.speaker",
        "profile": "p1",
        "speaker": {"id": "vp001a2b", "name": "Пользователь 1", "confident": false, "score": 0.50}
    }));
    let _ = plugin.call_tool("ma_playlists", &json!({})).await.unwrap();
    assert_eq!(log.lock().unwrap().last().unwrap().0, "Bearer shared_tok");

    // dialog.ended also clears active speaker.
    plugin.on_event(&json!({
        "type": "dialog.speaker",
        "profile": "p1",
        "speaker": {"id": "vp001a2b", "name": "Пользователь 1", "confident": true, "score": 0.80}
    }));
    plugin.on_event(&json!({"type": "dialog.ended", "profile": "p1"}));
    assert_eq!(plugin.active_speaker_id(), None);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn playlists_put_user_playlists_first_and_fallback_to_system() {
    let (url, _log) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "music/playlists/library_items" => json!([
                {"item_id": "1", "name": "500 Random tracks (from library)"},
                {"item_id": "2", "name": "All favorited tracks"},
                {"item_id": "3", "name": "Спорт"},
                {"item_id": "4", "name": "Infinite Mix (favorites)"},
                {"item_id": "5", "name": "Дорога"}
            ]),
            _ => json!([]),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("tok"));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, temp_dir("playlists-user"));
    let reply = plugin.call_tool("ma_playlists", &json!({})).await.unwrap();
    assert!(reply.contains("Спорт"));
    assert!(reply.contains("Дорога"));
    assert!(!reply.contains("500 Random tracks"));
    assert!(!reply.contains("All favorited tracks"));
    assert!(!reply.contains("Infinite Mix"));
    // User playlists come before any system ones (system ones are filtered out)
    assert!(reply.find("Спорт").unwrap() < reply.find("Дорога").unwrap());

    // When only system playlists exist, show them as fallback
    let (url2, _log2) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "music/playlists/library_items" => json!([
                {"item_id": "1", "name": "500 Random tracks (from library)"},
                {"item_id": "2", "name": "All favorited tracks"},
                {"item_id": "3", "name": "Random Artist (from library)"}
            ]),
            _ => json!([]),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings2 = Map::new();
    settings2.insert("ma_url".into(), json!(url2));
    settings2.insert("ma_token".into(), json!("tok"));
    let plugin2 = MusicAssistantPlugin::new_with_data_dir(&settings2, temp_dir("playlists-sys"));
    let reply2 = plugin2.call_tool("ma_playlists", &json!({})).await.unwrap();
    assert!(reply2.contains("системные") || reply2.contains("500 Random tracks"));
    assert!(reply2.contains("Random Artist (from library)"));
}

#[tokio::test]
async fn wave_prefers_my_wave_playlist_when_present() {
    let (url, log) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "players/all" => json!([{"player_id": "p1", "name": "Кухня", "available": true}]),
            "music/playlists/library_items" => json!([
                {"item_id": "1", "name": "Infinite Mix (library)", "uri": "library://playlist/1"},
                {"item_id": "2", "name": "my wave", "uri": "library://playlist/2"}
            ]),
            "player_queues/play_media" => json!({"ok": true}),
            _ => json!([]),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("tok"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, temp_dir("wave-my-wave"));
    let msg = plugin.call_tool("ma_wave", &json!({})).await.unwrap();
    assert!(msg.contains("my wave"));
    let calls = log.lock().unwrap();
    let play_call = calls.iter().find(|(_, cmd, _)| cmd == "player_queues/play_media").unwrap();
    assert_eq!(play_call.2["media"], json!(["library://playlist/2"]));
    assert_eq!(play_call.2["radio_mode"], false);
}



#[test]
fn sendspin_url_derivation_and_validation() {
    assert_eq!(
        sendspin::derive_sendspin_url("https://ma.example.org", "").unwrap(),
        "wss://ma.example.org/sendspin"
    );
    assert_eq!(
        sendspin::derive_sendspin_url("https://ma.example.org:8443/some/path", "").unwrap(),
        "wss://ma.example.org:8443/sendspin"
    );
    assert_eq!(
        sendspin::derive_sendspin_url("http://192.0.2.10:8095/", "").unwrap(),
        "ws://192.0.2.10:8095/sendspin"
    );
    assert_eq!(
        sendspin::fallback_sendspin_url("ws://192.0.2.10:8095/sendspin").as_deref(),
        Some("ws://192.0.2.10:8927/sendspin")
    );
    assert_eq!(
        sendspin::fallback_sendspin_url("ws://192.0.2.10:8927/sendspin"),
        None
    );
    assert_eq!(
        sendspin::fallback_sendspin_url("wss://ma.example.org/sendspin"),
        None
    );
    assert_eq!(
        sendspin::redact_ws_url("ws://user:pass@192.0.2.10:8095/sendspin?token=secret#frag"),
        "ws://192.0.2.10:8095/sendspin"
    );
    assert_eq!(
        sendspin::derive_sendspin_url("http://192.0.2.10:8095", "wss://custom.example/ws/sendspin")
            .unwrap(),
        "wss://custom.example/ws/sendspin"
    );
    assert_eq!(
        sendspin::derive_sendspin_url("http://192.0.2.10:8095", "ws://127.0.0.1:9000/sendspin/").unwrap(),
        "ws://127.0.0.1:9000/sendspin"
    );
    assert!(sendspin::derive_sendspin_url("http://192.0.2.10:8095", "http://bad/sendspin").is_err());
    assert!(sendspin::derive_sendspin_url("http://192.0.2.10:8095", "wss://user:pass@host/sendspin").is_err());
    assert!(sendspin::derive_sendspin_url("http://192.0.2.10:8095", "ws://host/sendspin\nx").is_err());
    assert!(sendspin::derive_sendspin_url("ftp://bad.host", "").is_err());
}

#[test]
fn sendspin_parse_audio_chunk() {
    let ts: i64 = 0x0102_0304_0506_0708;
    let mut frame = vec![4u8];
    frame.extend_from_slice(&ts.to_be_bytes());
    frame.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);

    let (parsed_ts, pcm) = sendspin::parse_audio_chunk(&frame).unwrap();
    assert_eq!(parsed_ts, ts);
    assert_eq!(pcm, &[1, 2, 3, 4, 5, 6, 7, 8]);

    // Wrong message type
    let mut bad_type = frame.clone();
    bad_type[0] = 3;
    assert!(sendspin::parse_audio_chunk(&bad_type).is_none());

    // Too short
    assert!(sendspin::parse_audio_chunk(&[4, 0, 0]).is_none());
}

#[test]
fn sendspin_scale_pcm16_le_cases() {
    let sample = |v: i16| v.to_le_bytes().to_vec();

    // gain = 0 -> silence
    let mut pcm = [sample(12345), sample(-12345)].concat();
    sendspin::scale_pcm16_le(&mut pcm, 0.0);
    assert_eq!(pcm, vec![0, 0, 0, 0]);

    // gain = 0.5
    let mut pcm = [sample(1000), sample(-1000)].concat();
    sendspin::scale_pcm16_le(&mut pcm, 0.5);
    let s0 = i16::from_le_bytes([pcm[0], pcm[1]]);
    let s1 = i16::from_le_bytes([pcm[2], pcm[3]]);
    assert_eq!(s0, 500);
    assert_eq!(s1, -500);

    // gain > 1 clamps to i16::MAX / i16::MIN
    let mut pcm = [sample(i16::MAX), sample(i16::MIN), sample(20000)].concat();
    sendspin::scale_pcm16_le(&mut pcm, 2.0);
    let a = i16::from_le_bytes([pcm[0], pcm[1]]);
    let b = i16::from_le_bytes([pcm[2], pcm[3]]);
    let c = i16::from_le_bytes([pcm[4], pcm[5]]);
    assert_eq!(a, i16::MAX);
    assert_eq!(b, i16::MIN);
    assert_eq!(c, i16::MAX);

    // odd trailing byte is left untouched and does not panic
    let mut pcm = [sample(1000), vec![0xAB]].concat();
    sendspin::scale_pcm16_le(&mut pcm, 0.5);
    assert_eq!(i16::from_le_bytes([pcm[0], pcm[1]]), 500);
    assert_eq!(pcm[2], 0xAB);
}

#[tokio::test]
async fn sendspin_mock_ws_hello_stream_chunks_and_end() {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex};
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let hello_seen = Arc::new(Mutex::new(false));
    let state_seen = Arc::new(Mutex::new(false));
    let hello_seen_c = hello_seen.clone();
    let state_seen_c = state_seen.clone();

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut write, mut read) = ws.split();

        // Receive client/hello
        let first = read.next().await.unwrap().unwrap();
        let first_json: Value =
            serde_json::from_str(first.into_text().unwrap().as_str()).unwrap();
        assert_eq!(first_json["type"], "client/hello");
        assert_eq!(first_json["payload"]["supported_roles"], json!(["player@v1"]));
        assert_eq!(first_json["payload"]["player@v1_support"]["buffer_capacity"], 192000);
        *hello_seen_c.lock().unwrap() = true;

        // Send server/hello
        write
            .send(Message::text(
                json!({
                    "type": "server/hello",
                    "payload": {"server_id": "mock-srv", "active_roles": ["player@v1"]}
                })
                .to_string(),
            ))
            .await
            .unwrap();

        // Receive client/state
        let second = read.next().await.unwrap().unwrap();
        let second_json: Value =
            serde_json::from_str(second.into_text().unwrap().as_str()).unwrap();
        assert_eq!(second_json["type"], "client/state");
        assert_eq!(second_json["payload"]["available"], true);
        assert_eq!(second_json["payload"]["player"]["volume"], 100);
        assert_eq!(second_json["payload"]["player"]["muted"], false);
        *state_seen_c.lock().unwrap() = true;

        // Send stream/start
        write
            .send(Message::text(
                json!({
                    "type": "stream/start",
                    "payload": {"player": {"codec": "pcm", "sample_rate": 48000, "channels": 2, "bit_depth": 16}}
                })
                .to_string(),
            ))
            .await
            .unwrap();

        // Send binary AUDIO_CHUNK larger than 23040 bytes to exercise splitting (30000 bytes raw PCM)
        let mut frame = vec![4u8];
        frame.extend_from_slice(&1_700_000_000_000_000i64.to_be_bytes());
        frame.extend_from_slice(&vec![0x11u8; 30_000]);
        write.send(Message::binary(frame)).await.unwrap();

        // Give client a moment to process chunks, then send stream/end
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        write
            .send(Message::text(
                json!({
                    "type": "stream/end",
                    "payload": {}
                })
                .to_string(),
            ))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    });

    let pcm_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let state_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let pcm_calls_c = pcm_calls.clone();
    let state_calls_c = state_calls.clone();

    struct RecordingSink {
        pcm: Arc<Mutex<Vec<Value>>>,
        state: Arc<Mutex<Vec<Value>>>,
    }
    impl sendspin::HostSink for RecordingSink {
        fn call(
            &self,
            method: &'static str,
            params: Value,
            _timeout: std::time::Duration,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Value, String>> + Send>,
        > {
            let pcm = self.pcm.clone();
            let state = self.state.clone();
            Box::pin(async move {
                match method {
                    "music.pcm" => {
                        pcm.lock().unwrap().push(params.clone());
                        if params.get("pcm").and_then(Value::as_str) == Some("") {
                            return Ok(json!({"active": false, "paced": true, "pcm": ""}));
                        }
                        return Ok(json!({"active": true, "paced": true, "pcm": params["pcm"]}));
                    }
                    "music.state" => {
                        state.lock().unwrap().push(params);
                        return Ok(Value::Null);
                    }
                    _ => {}
                }
                Ok(Value::Null)
            })
        }
    }

    let sink = Arc::new(RecordingSink {
        pcm: pcm_calls_c,
        state: state_calls_c,
    });
    let mut settings = Map::new();
    settings.insert("enabled".into(), json!(true));
    settings.insert("sendspin_enabled".into(), json!(true));
    settings.insert(
        "sendspin_url".into(),
        json!(format!("ws://{addr}/sendspin")),
    );
    let plugin = MusicAssistantPlugin::new_with_data_dir_and_host(
        &settings,
        temp_dir("sendspin-ws"),
        sink,
    );

    // Wait until stream/end's empty pcm call arrives (timeout 3s)
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let has_end = pcm_calls
            .lock()
            .unwrap()
            .iter()
            .any(|v| v.get("pcm").and_then(Value::as_str) == Some(""));
        if has_end || std::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    plugin.stop();
    let _ = server_task.await;

    assert!(*hello_seen.lock().unwrap());
    assert!(*state_seen.lock().unwrap());

    let calls = pcm_calls.lock().unwrap();
    // 2 data chunks (23040 + 6960) + 1 empty flush on stream/end
    assert_eq!(calls.len(), 3, "got calls: {calls:?}");
    assert_eq!(calls[0]["first"], true);
    assert_eq!(calls[1]["first"], false);
    assert_eq!(calls[2]["first"], true);
    assert_eq!(calls[2]["pcm"], "");

    for c in calls.iter() {
        let b64 = c["pcm"].as_str().unwrap();
        assert!(
            b64.len() <= sendspin::MAX_PCM_BASE64_CHARS,
            "chunk base64 too big: {}",
            b64.len()
        );
    }
    assert_eq!(calls[0]["pcm"].as_str().unwrap().len(), 30_720);
    // stream/start and stream/end should have pushed valid YaJarvis Remote music.state
    let st = state_calls.lock().unwrap();
    assert!(st.iter().any(|v| v["playing"] == true && v["active"] == true));
    assert!(st.iter().any(|v| v["playing"] == false && v["active"] == false));
}

#[tokio::test]
async fn resolve_player_when_local_sendspin_selects_sendspin_client_id() {
    let dir = temp_dir("local-sendspin");
    let (url, _log) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "players/all" => json!([]),
            _ => json!({}),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("shared_tok"));
    settings.insert("sendspin_enabled".into(), json!(true));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, dir.clone());

    plugin
        .update_state(|st| {
            st.selected_player_id = storage::LOCAL_SENDSPIN_ID.to_owned();
            st.selected_player_name = "Эта колонка (Sendspin)".to_owned();
            st.player_mode = storage::MODE_LOCAL_SENDSPIN.to_owned();
        })
        .unwrap();

    let expected_id = plugin.sendspin_client_id().to_owned();
    assert!(expected_id.starts_with("yajarvis-"));
    assert_eq!(expected_id.len(), "yajarvis-".len() + 8);

    // Not yet registered in MA -> clear error instead of sending bogus queue_id (HTTP 404).
    let err = plugin
        .resolve_player(&url, "shared_tok", false, &plugin.current_config(), None)
        .await
        .unwrap_err();
    assert!(err.contains(&expected_id));
    assert!(err.contains("не подключён"));

    // Registered in MA 2.11+ under an opaque player_id with uuid/protocol_id matching client_id.
    let expected_id_clone = expected_id.clone();
    let (url2, _log2) = spawn_mock_ma(move |cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "players/all" => json!([{
                "player_id": "pl0123456789ab",
                "provider": "sendspin",
                "name": format!("YaJarvis ({expected_id_clone})"),
                "display_name": format!("YaJarvis ({expected_id_clone})"),
                "available": true,
                "active_source": "pl0123456789ab",
                "device_info": { "identifiers": { "uuid": expected_id_clone } },
                "legacy_ids": [],
                "protocols": [{
                    "protocol_id": expected_id_clone,
                    "domain": "sendspin",
                    "role": "native",
                    "available": true
                }]
            }]),
            _ => json!({}),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let (pid, qid) = plugin
        .resolve_player(&url2, "shared_tok", false, &plugin.current_config(), None)
        .await
        .unwrap();
    assert_eq!(pid, "pl0123456789ab");
    assert_eq!(qid, "pl0123456789ab");

    // Explicit request with client_id also resolves to the MA opaque player_id.
    let (pid2, qid2) = plugin
        .resolve_player(
            &url2,
            "shared_tok",
            false,
            &plugin.current_config(),
            Some(&expected_id),
        )
        .await
        .unwrap();
    assert_eq!(pid2, "pl0123456789ab");
    assert_eq!(qid2, "pl0123456789ab");

    plugin.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn music_rpc_play_generic_query_routes_to_wave() {
    let dir = temp_dir("rpc-generic-play");
    let (url, log) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "players/all" => json!([{
                "player_id": "pl_room",
                "provider": "sendspin",
                "available": true,
                "active_source": "pl_room",
                "name": "YaJarvis (yajarvis-00000001)"
            }]),
            "music/playlists/library_items" => json!([
                {"item_id": "2", "name": "My Wave", "uri": "library://playlist/2"}
            ]),
            "player_queues/play_media" => json!({"ok": true}),
            _ => json!([]),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("shared_tok"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, dir.clone());
    plugin
        .update_state(|st| {
            st.selected_player_id = "pl_room".to_owned();
            st.player_mode = storage::MODE_MA_PLAYER.to_owned();
        })
        .unwrap();

    let resp = plugin
        .handle_music_rpc(&json!({"op": "play", "args": {"query": "музыка"}}))
        .await
        .unwrap();
    assert!(resp["value"].as_str().unwrap().contains("My Wave"));
    let calls = log.lock().unwrap();
    assert!(!calls.iter().any(|(_, cmd, _)| cmd == "music/search"));
    let play_call = calls
        .iter()
        .find(|(_, cmd, _)| cmd == "player_queues/play_media")
        .unwrap();
    assert_eq!(play_call.2["queue_id"], "pl_room");
    assert_eq!(play_call.2["media"], json!(["library://playlist/2"]));
    plugin.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ma_client_http_404_includes_redacted_details() {
    let (url, _log) = spawn_mock_ma(|_cmd, _args, _auth| {
        (
            StatusCode::NOT_FOUND,
            json!({"error_code": 10, "details": "The player is not available for secret_tok_xyz."}),
        )
    })
    .await;
    let client = MaClient::new();
    let err = client
        .call(&url, "secret_tok_xyz", "player_queues/play_media", json!({}))
        .await
        .unwrap_err();
    let msg = err.message_ru();
    assert!(msg.contains("HTTP 404"));
    assert!(msg.contains("The player is not available"));
    assert!(!msg.contains("secret_tok_xyz"));
    assert!(msg.contains("[redacted]"));
}

#[tokio::test]
async fn ma_client_per_request_timeout_overrides_default_for_play_media() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/api",
        post(|| async move {
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            (StatusCode::OK, Json(json!({"result": {"ok": true}})))
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let url = format!("http://{addr}");
    let client = MaClient::new();
    let err = client
        .call_with_timeout(
            &url,
            "tok",
            "player_queues/play_media",
            json!({}),
            std::time::Duration::from_millis(30),
        )
        .await
        .unwrap_err();
    assert!(err.message_ru().contains("таймаут"));
    let ok = client
        .call_with_timeout(
            &url,
            "tok",
            "player_queues/play_media",
            json!({}),
            std::time::Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(ok["ok"], true);
}

#[test]
fn generic_music_query_normalizes_and_excludes_empty() {
    assert!(!is_generic_music_query(""));
    assert!(!is_generic_music_query("   "));
    assert!(is_generic_music_query("музыка"));
    assert!(is_generic_music_query("Включи  музыку!"));
    assert!(is_generic_music_query("что-нибудь"));
    assert!(is_generic_music_query("чтонибудь"));
    assert!(is_generic_music_query("Play some music."));
    assert!(!is_generic_music_query("Король и Шут"));
}

#[tokio::test]
async fn music_rpc_snapshot_wraps_value_and_extracts_track_metadata() {
    let dir = temp_dir("rpc-snapshot-meta");
    let (url, _log) = spawn_mock_ma(|cmd, _args, _auth| {
        let result = match cmd.as_str() {
            "players/all" => json!([{
                "player_id": "pl_room",
                "provider": "sendspin",
                "available": true,
                "active_source": "pl_room",
                "name": "YaJarvis (yajarvis-00000002)"
            }]),
            "player_queues/get_active_queue" => json!({
                "queue_id": "pl_room",
                "state": "playing",
                "elapsed_time": 52.5,
                "current_item": {
                    "queue_item_id": "qi1",
                    "name": "Ленинград - Масштаб",
                    "duration": 170.0,
                    "image": {
                        "path": "https://music-avatars.example/cover.jpg",
                        "proxy_id": "abc123"
                    },
                    "media_item": {
                        "uri": "yandex_music://track/64329436",
                        "name": "Масштаб",
                        "duration": 170.0,
                        "artists": [{"name": "Ленинград"}]
                    }
                }
            }),
            _ => json!([]),
        };
        (StatusCode::OK, json!({"result": result}))
    })
    .await;
    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("shared_tok"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new_with_data_dir(&settings, dir.clone());
    plugin
        .update_state(|st| {
            st.selected_player_id = "pl_room".to_owned();
            st.player_mode = storage::MODE_MA_PLAYER.to_owned();
        })
        .unwrap();

    let resp = plugin
        .handle_music_rpc(&json!({"op": "snapshot", "args": null}))
        .await
        .unwrap();
    let val = &resp["value"];
    assert_eq!(val["source"], "music-assistant");
    assert_eq!(val["playing"], true);
    assert_eq!(val["paused"], false);
    assert_eq!(val["pos"], 52.5);
    assert_eq!(val["dur"], 170.0);
    assert_eq!(val["cover"], "https://music-avatars.example/cover.jpg");
    assert_eq!(val["track"]["Title"], "Масштаб");
    assert_eq!(val["track"]["Author"], "Ленинград");
    assert_eq!(val["track"]["ID"], "yandex_music://track/64329436");
    assert_eq!(val["track"]["Art"], "https://music-avatars.example/cover.jpg");
    assert_eq!(resp["state"]["active"], true);
    assert_eq!(resp["state"]["playing"], true);
    assert_eq!(resp["state"]["cur"]["Title"], "Масштаб");
    assert_eq!(resp["state"]["cur"]["Author"], "Ленинград");
    assert_eq!(resp["state"]["status"], "Ленинград — Масштаб");
    plugin.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn plugin_json_v0_3_0_manifest_checks() {
    let raw = include_str!("../../plugin.json");
    let manifest: Value = serde_json::from_str(raw).unwrap();
    assert_eq!(manifest["version"], "0.3.13");
    assert_eq!(manifest["min_core"], "0.11.9");
    assert_eq!(manifest["types"], json!(["music"]));

    let provides: Vec<&str> = manifest["provides"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(provides.contains(&"music"));

    let permissions: Vec<&str> = manifest["permissions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(permissions.contains(&"music.pcm"));

    let settings = manifest["settings"].as_array().unwrap();
    let keys: Vec<&str> = settings
        .iter()
        .map(|s| s["key"].as_str().unwrap())
        .collect();
    assert!(!keys.contains(&"default_player_id"));
    assert!(!keys.contains(&"profile_tokens"));
    assert!(keys.contains(&"sendspin_enabled"));
    assert!(keys.contains(&"sendspin_url"));
}

#[tokio::test]
async fn ma_client_falls_back_to_ws_when_api_returns_404() {
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_srv = seen.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let seen_conn = seen_srv.clone();
            tokio::spawn(async move {
                let mut peek = [0u8; 32];
                let Ok(n) = stream.peek(&mut peek).await else {
                    return;
                };
                if peek[..n].starts_with(b"POST /api") {
                    let mut tmp = [0u8; 2048];
                    let _ = stream.read(&mut tmp).await;
                    let _ = stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(WsMessage::Text(text))) = ws.next().await {
                    let Ok(req) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    let id = req["message_id"].as_str().unwrap_or("").to_owned();
                    let cmd = req["command"].as_str().unwrap_or("").to_owned();
                    seen_conn.lock().unwrap().push(cmd.clone());
                    let resp = match cmd.as_str() {
                        "auth" => {
                            assert_eq!(req["args"]["token"], "ws_tok_123");
                            json!({"message_id": id, "result": {"authenticated": true}})
                        }
                        "players/all" => {
                            json!({"message_id": id, "result": [{"player_id": "p1", "display_name": "Living Room"}]})
                        }
                        _ => json!({"message_id": id, "error_code": 1, "details": "unknown"}),
                    };
                    let _ = ws.send(WsMessage::Text(resp.to_string().into())).await;
                }
            });
        }
    });

    let client = MaClient::new();
    let players = client
        .players_all(&format!("http://{addr}"), "ws_tok_123")
        .await
        .unwrap();
    assert_eq!(players.len(), 1);
    assert_eq!(players[0]["player_id"], "p1");
    assert_eq!(*seen.lock().unwrap(), vec!["auth", "players/all"]);
}

#[tokio::test]
async fn music_rpc_library_playlist_items_play_playlist_and_enqueue() {
    let (url, log) = spawn_mock_ma(|cmd, args, _auth| match cmd.as_str() {
        "players/all" => (
            StatusCode::OK,
            json!({"result": [{"player_id": "p1", "name": "Room", "playback_state": "playing"}]}),
        ),
        "music/playlists/library_items" => (
            StatusCode::OK,
            json!({"result": {
                "items": [{
                    "item_id": "12",
                    "uri": "library://playlist/12",
                    "name": "Road Trip",
                    "owner": "vit",
                    "track_count": 2,
                    "metadata": {"images": [{"type": "thumb", "path": "https://img.example.org/pl12.jpg"}]}
                }]
            }}),
        ),
        "music/playlists/playlist_tracks" => {
            assert_eq!(args["provider_instance_id_or_domain"], "library");
            assert_eq!(args["item_id"], "12");
            (
                StatusCode::OK,
                json!({"result": [
                    {
                        "uri": "library://track/101",
                        "name": "First",
                        "artists": [{"name": "Artist A"}],
                        "duration": 180.0,
                        "metadata": {"images": [{"type": "thumb", "path": "https://img.example.org/t101.jpg"}]}
                    },
                    {
                        "uri": "library://track/102",
                        "name": "Second",
                        "artists": [{"name": "Artist B"}],
                        "duration": 200.0
                    }
                ]}),
            )
        }
        "player_queues/play_media" => (StatusCode::OK, json!({"result": null})),
        "player_queues/get_active_queue" => (
            StatusCode::OK,
            json!({"result": {"queue_id": "p1", "state": "playing", "elapsed_time": 0.0}}),
        ),
        _ => (StatusCode::OK, json!({"result": null})),
    })
    .await;

    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("tok"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new(&settings);

    let lib = plugin
        .handle_music_rpc(&json!({"op": "library", "args": {}}))
        .await
        .unwrap();
    let pls = lib["value"]["playlists"].as_array().unwrap();
    assert_eq!(pls.len(), 2);
    assert_eq!(pls[0]["ID"], VIRTUAL_LIKED_ID);
    assert_eq!(pls[0]["Title"], "Мне нравится");
    assert_eq!(pls[1]["ID"], "library://playlist/12");
    assert_eq!(pls[1]["Title"], "Road Trip");
    assert_eq!(pls[1]["Author"], "vit");
    assert_eq!(pls[1]["Count"], 2);
    assert_eq!(pls[1]["Art"], "https://img.example.org/pl12.jpg");

    let items = plugin
        .handle_music_rpc(&json!({"op": "playlist_items", "args": {"id": "library://playlist/12", "refresh": true}}))
        .await
        .unwrap();
    assert_eq!(items["value"]["total"], 2);
    assert_eq!(items["value"]["tracks"][0]["ID"], "library://track/101");
    assert_eq!(items["value"]["tracks"][0]["Art"], "https://img.example.org/t101.jpg");

    plugin
        .handle_music_rpc(&json!({
            "op": "play_playlist",
            "args": {"id": "library://playlist/12", "shuffle": true, "index": 1}
        }))
        .await
        .unwrap();

    plugin
        .handle_music_rpc(&json!({
            "op": "enqueue",
            "args": {"id": "library://track/102"}
        }))
        .await
        .unwrap();

    let calls = log.lock().unwrap();
    let play_calls: Vec<&Value> = calls
        .iter()
        .filter(|(_, c, _)| c == "player_queues/play_media")
        .map(|(_, _, a)| a)
        .collect();
    assert_eq!(play_calls.len(), 2);
    assert_eq!(play_calls[0]["media"], json!(["library://playlist/12"]));
    assert_eq!(play_calls[0]["option"], "replace");
    assert_eq!(play_calls[0]["shuffle"], true);
    assert_eq!(play_calls[0]["start_item"], "library://track/102");
    assert_eq!(play_calls[1]["media"], json!(["library://track/102"]));
    assert_eq!(play_calls[1]["option"], "add");
}

#[tokio::test]
async fn snapshot_requests_50_queue_items_and_clears_cover_when_missing() {
    let (url, log) = spawn_mock_ma(|cmd, _args, _auth| match cmd.as_str() {
        "players/all" => (
            StatusCode::OK,
            json!({"result": [{"player_id": "p1", "name": "Room", "playback_state": "playing"}]}),
        ),
        "player_queues/get_active_queue" => (
            StatusCode::OK,
            json!({"result": {
                "queue_id": "p1",
                "state": "playing",
                "elapsed_time": 12.0,
                "current_index": 0,
                "current_item": {
                    "queue_item_id": "q1",
                    "name": "No Cover Track",
                    "duration": 180.0,
                    "media_item": {
                        "uri": "library://track/99",
                        "name": "No Cover Track",
                        "artists": [{"name": "Band"}]
                    }
                }
            }}),
        ),
        "player_queues/items" => (StatusCode::OK, json!({"result": []})),
        _ => (StatusCode::OK, json!({"result": null})),
    })
    .await;

    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("tok"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new(&settings);

    let snap = plugin
        .handle_music_rpc(&json!({"op": "snapshot", "args": {}}))
        .await
        .unwrap();
    assert_eq!(snap["value"]["cover"], "");
    assert_eq!(snap["value"]["track"]["Art"], "");
    assert_eq!(snap["value"]["track"]["Thumb"], "");
    assert_eq!(snap["state"]["cover"], "");

    let calls = log.lock().unwrap();
    let q_call = calls
        .iter()
        .find(|(_, c, _)| c == "player_queues/items")
        .expect("player_queues/items called");
    assert_eq!(q_call.2["limit"], 50);
}

#[tokio::test]
async fn music_rpc_virtual_liked_playlist_items_and_play_liked() {
    let (url, log) = spawn_mock_ma(|cmd, args, _auth| match cmd.as_str() {
        "players/all" => (
            StatusCode::OK,
            json!({"result": [{"player_id": "p1", "name": "Room", "playback_state": "playing"}]}),
        ),
        "music/tracks/library_items" => {
            assert_eq!(args["favorite"], true);
            (
                StatusCode::OK,
                json!({"result": [
                    {
                        "uri": "library://track/7",
                        "name": "Fav One",
                        "favorite": true,
                        "artists": [{"name": "Artist 1"}],
                        "duration": 120.0
                    },
                    {
                        "uri": "library://track/8",
                        "name": "Fav Two",
                        "favorite": true,
                        "artists": [{"name": "Artist 2"}],
                        "duration": 150.0
                    }
                ]}),
            )
        }
        "player_queues/play_media" => (StatusCode::OK, json!({"result": null})),
        "player_queues/get_active_queue" => (
            StatusCode::OK,
            json!({"result": {"queue_id": "p1", "state": "playing", "elapsed_time": 0.0}}),
        ),
        _ => (StatusCode::OK, json!({"result": null})),
    })
    .await;

    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("tok"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new(&settings);

    let items = plugin
        .handle_music_rpc(&json!({"op": "playlist_items", "args": {"id": VIRTUAL_LIKED_ID}}))
        .await
        .unwrap();
    assert_eq!(items["value"]["total"], 2);
    assert_eq!(items["value"]["tracks"][0]["ID"], "library://track/7");

    plugin
        .handle_music_rpc(&json!({"op": "play_playlist", "args": {"id": VIRTUAL_LIKED_ID, "index": 1}}))
        .await
        .unwrap();

    plugin
        .handle_music_rpc(&json!({"op": "play_liked", "args": {"shuffle": true}}))
        .await
        .unwrap();

    let calls = log.lock().unwrap();
    let play_calls: Vec<&Value> = calls
        .iter()
        .filter(|(_, c, _)| c == "player_queues/play_media")
        .map(|(_, _, a)| a)
        .collect();
    assert_eq!(play_calls.len(), 2);
    assert_eq!(play_calls[0]["media"], json!(["library://track/7", "library://track/8"]));
    assert_eq!(play_calls[0]["start_item"], "library://track/8");
    assert_eq!(play_calls[1]["shuffle"], true);
}

#[test]
fn smart_select_playlist_ranks_exact_user_and_normalizes_ru() {
    let lists = vec![
        json!({"item_id": "1", "name": "All favorited tracks"}),
        json!({"item_id": "2", "name": "Вечерний джаз и соул"}),
        json!({"item_id": "3", "name": "Ёлка — Новый год"}),
        json!({"item_id": "4", "name": "Дорога"}),
        json!({"item_id": "5", "name": "Дорога домой 2026"}),
    ];
    assert_eq!(
        smart_select_playlist(&lists, "плейлист дорога").unwrap()["item_id"],
        "4"
    );
    assert_eq!(
        smart_select_playlist(&lists, "елка новый год").unwrap()["item_id"],
        "3"
    );
    assert_eq!(
        smart_select_playlist(&lists, "вечерний джаз").unwrap()["item_id"],
        "2"
    );
    assert!(is_liked_playlist_query("мои любимые треки"));
    assert!(is_liked_playlist_query("мне нравится"));
    assert_eq!(strip_shuffle_suffix("Дорога вперемешку"), ("Дорога".into(), true));
}

#[tokio::test]
async fn smart_playlist_tool_visibility_verification_library_fallback_and_preserve_queue() {
    let (url, log) = spawn_mock_ma(|cmd, args, _auth| match cmd.as_str() {
        "players/all" => (
            StatusCode::OK,
            json!({"result": [{"player_id": "p1", "name": "Room", "playback_state": "playing"}]}),
        ),
        "music/search" => {
            let q = args["search_query"].as_str().unwrap_or("");
            if q.contains("Teardrop") {
                (
                    StatusCode::OK,
                    json!({"result": {"tracks": [{
                        "uri": "spotify://track/t1",
                        "name": "Teardrop",
                        "artists": [{"name": "Massive Attack"}]
                    }]}}),
                )
            } else {
                (StatusCode::OK, json!({"result": {"tracks": []}}))
            }
        }
        "music/tracks/library_items" => {
            let q = args["search"].as_str().unwrap_or("");
            if q.contains("Breathe") {
                (
                    StatusCode::OK,
                    json!({"result": [{
                        "uri": "library://track/42",
                        "name": "Breathe",
                        "artists": [{"name": "Telepopmusik"}]
                    }]}),
                )
            } else {
                (StatusCode::OK, json!({"result": []}))
            }
        }
        "player_queues/play_media" => (StatusCode::OK, json!({"result": null})),
        "player_queues/get_active_queue" => (
            StatusCode::OK,
            json!({"result": {"queue_id": "p1", "state": "playing", "elapsed_time": 0.0}}),
        ),
        _ => (StatusCode::OK, json!({"result": null})),
    })
    .await;

    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("tok"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new(&settings);
    assert!(
        !plugin
            .tools()
            .iter()
            .any(|t| t["name"] == "ma_smart_playlist"),
        "disabled by default"
    );

    settings.insert("smart_playlist_enabled".into(), json!(true));
    settings.insert("smart_playlist_length".into(), json!(2));
    plugin.configure(&settings);
    assert!(
        plugin
            .tools()
            .iter()
            .any(|t| t["name"] == "ma_smart_playlist"),
        "exposed when enabled"
    );

    // 1. Nothing confirmed -> queue must NOT be modified.
    let miss_reply = plugin
        .call_tool(
            "ma_smart_playlist",
            &json!({"tracks": [{"artist": "Nobody", "title": "Nothing"}]}),
        )
        .await
        .unwrap();
    assert!(miss_reply.contains("не изменена"));
    assert!(
        !log.lock()
            .unwrap()
            .iter()
            .any(|(_, c, _)| c == "player_queues/play_media")
    );

    // 2. One via search, one via library fallback, one missing.
    let ok_reply = plugin
        .call_tool(
            "ma_smart_playlist",
            &json!({
                "tracks": [
                    {"artist": "Massive Attack", "title": "Teardrop"},
                    {"artist": "Ghost", "title": "Missing Track"},
                    {"artist": "Telepopmusik", "title": "Breathe"}
                ]
            }),
        )
        .await
        .unwrap();
    assert!(ok_reply.contains("2 треков"));
    assert!(ok_reply.contains("Missing Track"));

    let calls = log.lock().unwrap();
    let play_call = calls
        .iter()
        .find(|(_, c, _)| c == "player_queues/play_media")
        .expect("play_media called");
    assert_eq!(
        play_call.2["media"],
        json!(["spotify://track/t1", "library://track/42"])
    );
}

#[tokio::test]
async fn virtual_liked_per_user_uses_exact_bound_token() {
    let (url, log) = spawn_mock_ma(|cmd, _args, auth| match cmd.as_str() {
        "music/playlists/library_items" => (StatusCode::OK, json!({"result": []})),
        "music/tracks/library_items" => {
            if auth.contains("vit_tok") {
                (
                    StatusCode::OK,
                    json!({"result": [{"uri": "library://track/1", "name": "Vit Track", "favorite": true}]}),
                )
            } else {
                (
                    StatusCode::OK,
                    json!({"result": [{"uri": "library://track/2", "name": "Home Track", "favorite": true}]}),
                )
            }
        }
        _ => (StatusCode::OK, json!({"result": null})),
    })
    .await;

    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("home_tok"));
    settings.insert("profile_tokens".into(), json!("cb8fce62=vit_tok"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new(&settings);

    let lib = plugin
        .handle_music_rpc(&json!({"op": "library", "args": {}}))
        .await
        .unwrap();
    let pls = lib["value"]["playlists"].as_array().unwrap();
    assert_eq!(pls.len(), 2);
    assert_eq!(pls[0]["ID"], "yajarvis://playlist/liked");
    assert_eq!(pls[0]["Title"], "Мне нравится — Дом");
    assert_eq!(pls[1]["ID"], "yajarvis://playlist/liked/cb8fce62");
    assert!(pls[1]["Title"].as_str().unwrap().starts_with("Мне нравится — "));

    let vit = plugin
        .handle_music_rpc(&json!({"op": "playlist_items", "args": {"id": "yajarvis://playlist/liked/cb8fce62"}}))
        .await
        .unwrap();
    assert_eq!(vit["value"]["tracks"][0]["Title"], "Vit Track");

    let home = plugin
        .handle_music_rpc(&json!({"op": "playlist_items", "args": {"id": "yajarvis://playlist/liked"}}))
        .await
        .unwrap();
    assert_eq!(home["value"]["tracks"][0]["Title"], "Home Track");

    let calls = log.lock().unwrap();
    let fav_auths: Vec<&str> = calls
        .iter()
        .filter(|(_, c, _)| c == "music/tracks/library_items")
        .map(|(a, _, _)| a.as_str())
        .collect();
    assert_eq!(fav_auths, vec!["Bearer vit_tok", "Bearer home_tok"]);
}

#[tokio::test]
async fn music_rpc_queue_move_calls_ma_move_item() {
    let (url, log) = spawn_mock_ma(|cmd, _args, _auth| match cmd.as_str() {
        "players/all" => (
            StatusCode::OK,
            json!({"result": [{"player_id": "p1", "name": "Room", "playback_state": "playing"}]}),
        ),
        "player_queues/get_active_queue" => (
            StatusCode::OK,
            json!({"result": {"queue_id": "p1", "state": "playing", "current_index": 0, "elapsed_time": 1.0}}),
        ),
        "player_queues/items" => (
            StatusCode::OK,
            json!({"result": [
                {"queue_item_id": "qi-10", "name": "Track A", "media_item": {"uri": "library://track/10", "name": "Track A"}},
                {"queue_item_id": "qi-20", "name": "Track B", "media_item": {"uri": "library://track/20", "name": "Track B"}},
                {"queue_item_id": "qi-30", "name": "Track C", "media_item": {"uri": "library://track/30", "name": "Track C"}}
            ]}),
        ),
        "player_queues/move_item" => (StatusCode::OK, json!({"result": null})),
        _ => (StatusCode::OK, json!({"result": null})),
    })
    .await;

    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("tok"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new(&settings);

    plugin
        .handle_music_rpc(&json!({
            "op": "queue_move",
            "args": {"index": 2, "to": 0, "expected": "library://track/30"}
        }))
        .await
        .unwrap();

    let calls = log.lock().unwrap();
    let mv = calls
        .iter()
        .find(|(_, c, _)| c == "player_queues/move_item")
        .expect("move_item called");
    assert_eq!(mv.2["queue_id"], "p1");
    assert_eq!(mv.2["queue_item_id"], "qi-30");
    assert_eq!(mv.2["pos_shift"], -2);
}

#[test]
fn pick_best_search_item_handles_translit_fuzzy_and_artist_priority() {
    let types = ["track", "artist", "album", "playlist", "radio"];
    let res1 = json!({
        "tracks": [
            {"uri": "yandex_music://track/1", "name": "Перед Казнью", "artists": [{"name": "Plamenev"}]},
            {"uri": "yandex_music://track/2", "name": "Ночь перед боем", "artists": [{"name": "Plamenev"}]}
        ]
    });
    let best1 = pick_best_search_item(&res1, &types, "Пламя в ночь перед боем").unwrap();
    assert_eq!(best1.uri, "yandex_music://track/2");
    assert_eq!(best1.title, "Ночь перед боем");
    assert_eq!(best1.author, "Plamenev");

    let res2 = json!({
        "tracks": [
            {"uri": "library://track/158", "name": "Out of Death (Female)", "artists": [{"name": "Plamenev"}]}
        ],
        "artists": [
            {"uri": "yandex_music://artist/9588066", "name": "Plamenev"}
        ]
    });
    let best2 = pick_best_search_item(&res2, &types, "Пламенев").unwrap();
    assert_eq!(best2.uri, "yandex_music://artist/9588066");
    assert_eq!(best2.title, "Plamenev");
}

#[tokio::test]
async fn music_rpc_play_returns_structured_track_value() {
    let (url, _log) = spawn_mock_ma(|cmd, _args, _auth| match cmd.as_str() {
        "players/all" => (
            StatusCode::OK,
            json!({"result": [{"player_id": "p1", "name": "Room", "playback_state": "playing"}]}),
        ),
        "music/search" => (
            StatusCode::OK,
            json!({"result": {"tracks": [
                {"uri": "yandex_music://track/2", "name": "Ночь перед боем", "artists": [{"name": "Plamenev"}]}
            ]}}),
        ),
        "player_queues/play_media" => (StatusCode::OK, json!({"result": null})),
        "player_queues/get_active_queue" => (
            StatusCode::OK,
            json!({"result": {"queue_id": "p1", "state": "playing", "elapsed_time": 0.0}}),
        ),
        _ => (StatusCode::OK, json!({"result": null})),
    })
    .await;

    let mut settings = Map::new();
    settings.insert("ma_url".into(), json!(url));
    settings.insert("ma_token".into(), json!("tok"));
    settings.insert("sendspin_enabled".into(), json!(false));
    let plugin = MusicAssistantPlugin::new(&settings);

    let out = plugin
        .handle_music_rpc(&json!({"op": "play", "args": {"query": "Пламенев Ночь перед боем"}}))
        .await
        .unwrap();
    assert_eq!(out["value"]["Title"], "Ночь перед боем");
    assert_eq!(out["value"]["Author"], "Plamenev");
    assert_eq!(out["value"]["track"]["Title"], "Ночь перед боем");
}
