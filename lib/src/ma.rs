//! Minimal HTTP client for the Music Assistant 2.11+ JSON command API (`POST {ma_url}/api`).

use futures_util::{SinkExt, StreamExt};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message as WsMessage;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const PLAY_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaError {
    InvalidUrl,
    InvalidInput(String),
    UserNotPermitted,
    HttpStatus(u16, Option<String>),
    ResponseTooLarge,
    BadResponse(String),
    Network(String),
}

impl MaError {
    pub fn message_ru(&self) -> String {
        match self {
            MaError::InvalidUrl => "Некорректный адрес Music Assistant. Укажите http:// или https:// без параметров.".into(),
            MaError::InvalidInput(msg) => msg.clone(),
            MaError::UserNotPermitted => "Токен пользователя Music Assistant отклонён или недостаточно прав.".into(),
            MaError::HttpStatus(code, Some(detail)) if !detail.is_empty() => {
                format!("Ошибка Music Assistant (HTTP {code}): {detail}")
            }
            MaError::HttpStatus(code, _) => format!("Ошибка Music Assistant (HTTP {code})."),
            MaError::ResponseTooLarge => "Ответ Music Assistant слишком большой.".into(),
            MaError::BadResponse(msg) => format!("Неожиданный ответ Music Assistant: {msg}"),
            MaError::Network(msg) => format!("Не удалось подключиться к Music Assistant: {msg}"),
        }
    }
}

/// Validates and normalizes `ma_url` (strips trailing `/`). Rejects userinfo, query, fragment, and invalid ports.
pub fn normalize_ma_url(raw: &str) -> Result<String, MaError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.len() > 256 {
        return Err(MaError::InvalidUrl);
    }
    if trimmed.contains(['\r', '\n', ' ', '\t', '?', '#']) {
        return Err(MaError::InvalidUrl);
    }
    let rest = if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        r
    } else {
        return Err(MaError::InvalidUrl);
    };
    if rest.is_empty() {
        return Err(MaError::InvalidUrl);
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(MaError::InvalidUrl);
    }
    // Validate optional port (supporting IPv6 bracket notation `[::1]:8095`).
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((host, tail)) = after_bracket.split_once(']') else {
            return Err(MaError::InvalidUrl);
        };
        if host.is_empty() {
            return Err(MaError::InvalidUrl);
        }
        if !tail.is_empty() {
            let port_str = tail.strip_prefix(':').ok_or(MaError::InvalidUrl)?;
            let port: u16 = port_str.parse().map_err(|_| MaError::InvalidUrl)?;
            if port == 0 {
                return Err(MaError::InvalidUrl);
            }
        }
    } else if let Some((host, port_str)) = authority.split_once(':') {
        if host.is_empty() || port_str.contains(':') {
            return Err(MaError::InvalidUrl);
        }
        let port: u16 = port_str.parse().map_err(|_| MaError::InvalidUrl)?;
        if port == 0 {
            return Err(MaError::InvalidUrl);
        }
    }
    Ok(trimmed.to_owned())
}

/// Rejects empty tokens or tokens containing whitespace / control characters.
pub fn normalize_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 {
        return None;
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Checks that a media URI looks like a Music Assistant / provider URI without control chars.
pub fn is_safe_ma_uri(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || s.len() > 512 {
        return false;
    }
    if s.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with('/') || lower.starts_with("file:") || lower.starts_with("javascript:") {
        return false;
    }
    s.contains("://")
}

/// Wraps a seed media URI into an MA 2.11+ dynamic `radio_playlist://playlist/<seed-uri>`.
/// Already-wrapped `radio_playlist://` URIs are returned as-is.
pub fn to_radio_playlist_uri(raw: &str) -> Option<String> {
    let s = raw.trim();
    if !is_safe_ma_uri(s) {
        return None;
    }
    if s.to_ascii_lowercase().starts_with("radio_playlist://") {
        return Some(s.to_owned());
    }
    let wrapped = format!("radio_playlist://playlist/{s}");
    is_safe_ma_uri(&wrapped).then_some(wrapped)
}

/// Checks playlist/item IDs against path traversal, whitespace, query/fragment, and control chars.
pub fn is_safe_id(raw: &str) -> bool {
    let s = raw.trim();
    !s.is_empty()
        && s.len() <= 128
        && !s.contains(['/', '\\', '?', '#'])
        && !s.contains("..")
        && s.chars().all(|c| !c.is_control() && !c.is_whitespace())
}

#[derive(Clone)]
pub struct MaClient {
    http: reqwest::Client,
    msg_counter: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Default for MaClient {
    fn default() -> Self {
        Self::new()
    }
}

impl MaClient {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .connect_timeout(Duration::from_secs(4))
            .user_agent("yajarvis-plugin-music-assistant/0.3.4")
            .build()
            .expect("reqwest client");
        Self {
            http,
            msg_counter: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1)),
        }
    }

    /// Executes a single Music Assistant API command with the given token.
    /// Tokens are never logged or included in error strings.
    pub async fn call(
        &self,
        ma_url: &str,
        token: &str,
        command: &str,
        args: Value,
    ) -> Result<Value, MaError> {
        self.call_with_timeout(ma_url, token, command, args, DEFAULT_TIMEOUT)
            .await
    }

    pub async fn call_with_timeout(
        &self,
        ma_url: &str,
        token: &str,
        command: &str,
        args: Value,
        timeout: Duration,
    ) -> Result<Value, MaError> {
        let base = normalize_ma_url(ma_url)?;
        let tok = normalize_token(token).ok_or(MaError::UserNotPermitted)?;
        let endpoint = format!("{base}/api");
        let id = self
            .msg_counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let body = json!({
            "message_id": format!("yj-{id}"),
            "command": command,
            "args": args,
        });
        let mut resp = self
            .http
            .post(&endpoint)
            .timeout(timeout)
            .bearer_auth(&tok)
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| MaError::Network(sanitize_reqwest_error(&e)))?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(MaError::UserNotPermitted);
        }
        if !status.is_success() {
            let detail = read_error_detail(&mut resp, &tok).await;
            if status == StatusCode::NOT_FOUND && detail.is_none() {
                match self.call_ws(&base, &tok, command, &args, timeout).await {
                    Ok(val) => return Ok(val),
                    Err(MaError::UserNotPermitted) => return Err(MaError::UserNotPermitted),
                    Err(ws_err) => {
                        eprintln!(
                            "music-assistant: /api returned 404, /ws fallback failed: {}",
                            ws_err.message_ru()
                        );
                    }
                }
            }
            return Err(MaError::HttpStatus(status.as_u16(), detail));
        }
        if let Some(len) = resp.content_length()
            && len > MAX_RESPONSE_BYTES as u64
        {
            return Err(MaError::ResponseTooLarge);
        }
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| MaError::Network(sanitize_reqwest_error(&e)))?
        {
            if buf.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(MaError::ResponseTooLarge);
            }
            buf.extend_from_slice(&chunk);
        }
        if buf.is_empty() {
            return Ok(Value::Null);
        }
        let val: Value =
            serde_json::from_slice(&buf).map_err(|_| MaError::BadResponse("невалидный JSON".into()))?;
        parse_ma_response_value(&val, &tok)
    }

    /// Fallback for Music Assistant installations without the HTTP `/api` endpoint.
    async fn call_ws(
        &self,
        base_url: &str,
        token: &str,
        command: &str,
        args: &Value,
        timeout: Duration,
    ) -> Result<Value, MaError> {
        let ws_base = if let Some(rest) = base_url.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = base_url.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            return Err(MaError::InvalidUrl);
        };
        let ws_url = format!("{ws_base}/ws");
        let cmd_id = format!(
            "yj-{}",
            self.msg_counter
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let run = async {
            let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url)
                .await
                .map_err(|_| MaError::Network("ошибка WebSocket-подключения к /ws".into()))?;
            let mut last_result = Value::Null;
            for (id, method, params) in [
                ("auth", "auth", json!({"token": token})),
                (cmd_id.as_str(), command, args.clone()),
            ] {
                let req = json!({"message_id": id, "command": method, "args": params});
                ws.send(WsMessage::Text(req.to_string().into()))
                    .await
                    .map_err(|_| MaError::Network("ошибка отправки команды в /ws".into()))?;
                loop {
                    let msg = ws
                        .next()
                        .await
                        .ok_or_else(|| MaError::Network("соединение /ws закрыто".into()))?
                        .map_err(|_| MaError::Network("ошибка приёма из /ws".into()))?;
                    if msg.is_close() {
                        return Err(MaError::Network("сервер закрыл соединение /ws".into()));
                    }
                    if !msg.is_text() && !msg.is_binary() {
                        continue;
                    }
                    let data = msg.into_data();
                    if data.len() > MAX_RESPONSE_BYTES {
                        return Err(MaError::ResponseTooLarge);
                    }
                    let val: Value = serde_json::from_slice(&data)
                        .map_err(|_| MaError::BadResponse("невалидный JSON из /ws".into()))?;
                    if val.get("message_id").and_then(Value::as_str) != Some(id) {
                        continue;
                    }
                    let res = parse_ma_response_value(&val, token)?;
                    if id == "auth"
                        && res != Value::Bool(true)
                        && res.get("authenticated") != Some(&Value::Bool(true))
                    {
                        return Err(MaError::UserNotPermitted);
                    }
                    last_result = res;
                    break;
                }
            }
            let _ = ws.close(None).await;
            Ok(last_result)
        };
        tokio::time::timeout(timeout, run)
            .await
            .map_err(|_| MaError::Network("таймаут /ws".into()))?
    }

    pub async fn players_all(&self, ma_url: &str, token: &str) -> Result<Vec<Value>, MaError> {
        let v = self.call(ma_url, token, "players/all", json!({})).await?;
        Ok(extract_array(v))
    }

    /// Best-effort list of Music Assistant users (`auth/users`) used as panel hints.
    pub async fn auth_users(&self, ma_url: &str, token: &str) -> Result<Vec<Value>, MaError> {
        let v = self.call(ma_url, token, "auth/users", json!({})).await?;
        if let Some(arr) = v.as_array() {
            return Ok(arr.clone());
        }
        for key in ["items", "users", "result"] {
            if let Some(arr) = v.get(key).and_then(Value::as_array) {
                return Ok(arr.clone());
            }
        }
        Ok(Vec::new())
    }

    pub async fn active_queue(
        &self,
        ma_url: &str,
        token: &str,
        player_id: &str,
    ) -> Result<Value, MaError> {
        if !is_safe_id(player_id) {
            return Err(MaError::InvalidInput("Некорректный player_id.".into()));
        }
        self.call(
            ma_url,
            token,
            "player_queues/get_active_queue",
            json!({"player_id": player_id}),
        )
        .await
    }

    pub async fn search(
        &self,
        ma_url: &str,
        token: &str,
        query: &str,
        media_types: &[&str],
        limit: usize,
    ) -> Result<Value, MaError> {
        self.search_with_timeout(ma_url, token, query, media_types, limit, PLAY_TIMEOUT)
            .await
    }

    pub async fn search_with_timeout(
        &self,
        ma_url: &str,
        token: &str,
        query: &str,
        media_types: &[&str],
        limit: usize,
        timeout: Duration,
    ) -> Result<Value, MaError> {
        let q: String = query.trim().chars().take(256).collect();
        if q.is_empty() {
            return Err(MaError::InvalidInput("Пустой поисковый запрос.".into()));
        }
        let types: Vec<Value> = media_types.iter().map(|t| json!(t)).collect();
        self.call_with_timeout(
            ma_url,
            token,
            "music/search",
            json!({
                "search_query": q,
                "media_types": types,
                "limit": limit.clamp(1, 20),
                "library_only": false
            }),
            timeout,
        )
        .await
    }

    pub async fn library_search_tracks(
        &self,
        ma_url: &str,
        token: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Value>, MaError> {
        let q: String = query.trim().chars().take(256).collect();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let v = self
            .call(
                ma_url,
                token,
                "music/tracks/library_items",
                json!({
                    "search": q,
                    "limit": limit.clamp(1, 20),
                    "offset": 0
                }),
            )
            .await?;
        Ok(extract_array(v))
    }

    pub async fn play_media(
        &self,
        ma_url: &str,
        token: &str,
        queue_id: &str,
        uris: &[String],
        option: &str,
        radio_mode: bool,
    ) -> Result<Value, MaError> {
        self.play_media_opts(ma_url, token, queue_id, uris, option, radio_mode, false, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn play_media_opts(
        &self,
        ma_url: &str,
        token: &str,
        queue_id: &str,
        uris: &[String],
        option: &str,
        radio_mode: bool,
        shuffle: bool,
        start_item: Option<&str>,
    ) -> Result<Value, MaError> {
        if !is_safe_id(queue_id) {
            return Err(MaError::InvalidInput("Некорректный queue_id.".into()));
        }
        // MA 2.11+ deprecates `radio_mode=true` in favor of `radio_playlist://playlist/<seed>`.
        let media_uris: Vec<String> = uris
            .iter()
            .filter_map(|u| {
                let s = u.trim();
                if radio_mode {
                    to_radio_playlist_uri(s)
                } else {
                    is_safe_ma_uri(s).then(|| s.to_owned())
                }
            })
            .take(50)
            .collect();
        if media_uris.is_empty() {
            return Err(MaError::InvalidInput("Не найдено подходящих URI для воспроизведения.".into()));
        }
        let opt = match option {
            "play" | "add" | "next" | "replace" => option,
            _ => "play",
        };
        let mut payload = json!({
            "queue_id": queue_id,
            "media": media_uris,
            "option": opt,
            "radio_mode": false
        });
        if shuffle {
            payload["shuffle"] = json!(true);
        }
        if let Some(si) = start_item.map(str::trim).filter(|s| is_safe_ma_uri(s)) {
            payload["start_item"] = json!(si);
        }
        self.call_with_timeout(ma_url, token, "player_queues/play_media", payload, PLAY_TIMEOUT)
            .await
    }

    pub async fn library_playlists(
        &self,
        ma_url: &str,
        token: &str,
        limit: usize,
    ) -> Result<Vec<Value>, MaError> {
        let v = self
            .call(
                ma_url,
                token,
                "music/playlists/library_items",
                json!({
                    "limit": limit.clamp(1, 200),
                    "offset": 0,
                    "order_by": "sort_name"
                }),
            )
            .await?;
        Ok(extract_array(v))
    }

    pub async fn playlist_tracks(
        &self,
        ma_url: &str,
        token: &str,
        db_playlist_id: &str,
    ) -> Result<Vec<Value>, MaError> {
        if !is_safe_id(db_playlist_id) {
            return Err(MaError::InvalidInput("Некорректный ID плейлиста.".into()));
        }
        let v = self
            .call(
                ma_url,
                token,
                "music/playlists/playlist_tracks",
                json!({"db_playlist_id": db_playlist_id}),
            )
            .await?;
        Ok(extract_array(v))
    }

    pub async fn playlist_tracks_by_ref(
        &self,
        ma_url: &str,
        token: &str,
        provider: &str,
        item_id: &str,
        force_refresh: bool,
    ) -> Result<Vec<Value>, MaError> {
        if !is_safe_id(provider) || !is_safe_id(item_id) {
            return Err(MaError::InvalidInput("Некорректный ID плейлиста.".into()));
        }
        let v = self
            .call(
                ma_url,
                token,
                "music/playlists/playlist_tracks",
                json!({
                    "provider_instance_id_or_domain": provider,
                    "item_id": item_id,
                    "force_refresh": force_refresh,
                    "limit": 500,
                    "offset": 0
                }),
            )
            .await?;
        Ok(extract_array(v))
    }

    pub async fn add_playlist_tracks(
        &self,
        ma_url: &str,
        token: &str,
        db_playlist_id: &str,
        uris: &[String],
    ) -> Result<Value, MaError> {
        if !is_safe_id(db_playlist_id) {
            return Err(MaError::InvalidInput("Некорректный ID плейлиста.".into()));
        }
        let safe_uris: Vec<&str> = uris
            .iter()
            .map(|u| u.trim())
            .filter(|u| is_safe_ma_uri(u))
            .take(20)
            .collect();
        if safe_uris.is_empty() {
            return Err(MaError::InvalidInput("Не найден URI трека для добавления.".into()));
        }
        self.call(
            ma_url,
            token,
            "music/playlists/add_playlist_tracks",
            json!({"db_playlist_id": db_playlist_id, "uris": safe_uris}),
        )
        .await
    }

    pub async fn remove_playlist_tracks(
        &self,
        ma_url: &str,
        token: &str,
        db_playlist_id: &str,
        positions: &[usize],
    ) -> Result<Value, MaError> {
        if !is_safe_id(db_playlist_id) {
            return Err(MaError::InvalidInput("Некорректный ID плейлиста.".into()));
        }
        // Descending order prevents index shifting when MA deletes sequentially.
        let mut sorted: Vec<usize> = positions.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        sorted.reverse();
        sorted.truncate(50);
        if sorted.is_empty() {
            return Err(MaError::InvalidInput("Трек не найден в плейлисте.".into()));
        }
        self.call(
            ma_url,
            token,
            "music/playlists/remove_playlist_tracks",
            json!({"db_playlist_id": db_playlist_id, "positions_to_remove": sorted}),
        )
        .await
    }

    pub async fn library_favorite_tracks(
        &self,
        ma_url: &str,
        token: &str,
        limit: usize,
    ) -> Result<Vec<Value>, MaError> {
        self.library_favorite_tracks_ordered(ma_url, token, limit, "random")
            .await
    }

    pub async fn library_favorite_tracks_ordered(
        &self,
        ma_url: &str,
        token: &str,
        limit: usize,
        order_by: &str,
    ) -> Result<Vec<Value>, MaError> {
        let v = self
            .call(
                ma_url,
                token,
                "music/tracks/library_items",
                json!({
                    "limit": limit.clamp(5, 200),
                    "offset": 0,
                    "favorite": true,
                    "order_by": order_by
                }),
            )
            .await?;
        let items = extract_array(v);
        // Guard against MA versions where `favorite=true` filter is ignored.
        let filtered: Vec<Value> = items
            .into_iter()
            .filter(|it| it.get("favorite").and_then(Value::as_bool) == Some(true))
            .collect();
        Ok(filtered)
    }

    pub async fn library_recent_tracks(
        &self,
        ma_url: &str,
        token: &str,
        limit: usize,
    ) -> Result<Vec<Value>, MaError> {
        let v = self
            .call(
                ma_url,
                token,
                "music/tracks/library_items",
                json!({
                    "limit": limit.clamp(5, 100),
                    "offset": 0,
                    "order_by": "timestamp_added_desc"
                }),
            )
            .await?;
        Ok(extract_array(v))
    }

    /// Sets per-user favorite state via MA 2.11+ `music/favorites/set_item`.
    /// `Some(true)` = like, `Some(false)` = dislike, `None` = clear.
    /// For non-`library://` provider URIs (e.g. tracks from radio/wave), adds the item
    /// to the MA library first so likes/dislikes persist in `music/tracks/library_items`.
    pub async fn set_favorite(
        &self,
        ma_url: &str,
        token: &str,
        uri: &str,
        favorite: Option<bool>,
    ) -> Result<Value, MaError> {
        let trimmed = uri.trim();
        if !is_safe_ma_uri(trimmed) {
            return Err(MaError::InvalidInput("Некорректный URI трека для избранного.".into()));
        }
        let target_uri = if favorite.is_some()
            && !trimmed.to_ascii_lowercase().starts_with("library://")
        {
            match self
                .call(
                    ma_url,
                    token,
                    "music/library/add_item",
                    json!({"item": trimmed}),
                )
                .await
            {
                Ok(added) => {
                    let lib_uri = added
                        .get("uri")
                        .and_then(Value::as_str)
                        .filter(|s| s.to_ascii_lowercase().starts_with("library://") && is_safe_ma_uri(s))
                        .map(str::to_owned);
                    if let Some(u) = lib_uri {
                        u
                    } else {
                        let mt = added.get("media_type").and_then(Value::as_str).unwrap_or("track");
                        let id = added.get("item_id").and_then(Value::as_str).unwrap_or("");
                        if is_safe_id(id) && matches!(mt, "track" | "artist" | "album" | "playlist" | "radio") {
                            format!("library://{mt}/{id}")
                        } else {
                            trimmed.to_owned()
                        }
                    }
                }
                Err(e) => {
                    eprintln!("music-assistant: library/add_item failed before set_item: {}", e.message_ru());
                    trimmed.to_owned()
                }
            }
        } else {
            trimmed.to_owned()
        };
        let fav_val = match favorite {
            Some(b) => json!(b),
            None => Value::Null,
        };
        self.call(
            ma_url,
            token,
            "music/favorites/set_item",
            json!({"item": target_uri, "favorite": fav_val}),
        )
        .await
    }

    pub async fn add_favorite(&self, ma_url: &str, token: &str, uri: &str) -> Result<Value, MaError> {
        if !is_safe_ma_uri(uri) {
            return Err(MaError::InvalidInput("Некорректный URI трека для избранного.".into()));
        }
        self.call(
            ma_url,
            token,
            "music/favorites/add_item",
            json!({"item": uri.trim()}),
        )
        .await
    }

    pub async fn remove_favorite(
        &self,
        ma_url: &str,
        token: &str,
        media_type: &str,
        library_item_id: &str,
    ) -> Result<Value, MaError> {
        if !is_safe_id(library_item_id) {
            return Err(MaError::InvalidInput("Трек не найден в библиотеке избранного.".into()));
        }
        let mt = match media_type {
            "track" | "artist" | "album" | "playlist" | "radio" => media_type,
            _ => "track",
        };
        self.call(
            ma_url,
            token,
            "music/favorites/remove_item",
            json!({"media_type": mt, "library_item_id": library_item_id}),
        )
        .await
    }

    pub async fn queue_items(
        &self,
        ma_url: &str,
        token: &str,
        queue_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Value>, MaError> {
        if !is_safe_id(queue_id) {
            return Err(MaError::InvalidInput("Некорректный queue_id.".into()));
        }
        let v = self
            .call(
                ma_url,
                token,
                "player_queues/items",
                json!({
                    "queue_id": queue_id,
                    "offset": offset,
                    "limit": limit.clamp(1, 50)
                }),
            )
            .await?;
        Ok(extract_array(v))
    }

    pub async fn play_queue_index(
        &self,
        ma_url: &str,
        token: &str,
        queue_id: &str,
        index: usize,
    ) -> Result<Value, MaError> {
        if !is_safe_id(queue_id) {
            return Err(MaError::InvalidInput("Некорректный queue_id.".into()));
        }
        self.call(
            ma_url,
            token,
            "player_queues/play_index",
            json!({"queue_id": queue_id, "index": index}),
        )
        .await
    }

    pub async fn delete_queue_item(
        &self,
        ma_url: &str,
        token: &str,
        queue_id: &str,
        index: usize,
    ) -> Result<Value, MaError> {
        if !is_safe_id(queue_id) {
            return Err(MaError::InvalidInput("Некорректный queue_id.".into()));
        }
        self.call(
            ma_url,
            token,
            "player_queues/delete_item",
            json!({"queue_id": queue_id, "item_id_or_index": index}),
        )
        .await
    }

    pub async fn move_queue_item(
        &self,
        ma_url: &str,
        token: &str,
        queue_id: &str,
        queue_item_id: &str,
        pos_shift: i64,
    ) -> Result<Value, MaError> {
        if !is_safe_id(queue_id) || !is_safe_id(queue_item_id) {
            return Err(MaError::InvalidInput("Некорректный ID очереди.".into()));
        }
        self.call(
            ma_url,
            token,
            "player_queues/move_item",
            json!({
                "queue_id": queue_id,
                "queue_item_id": queue_item_id,
                "pos_shift": pos_shift
            }),
        )
        .await
    }

    pub async fn seek_queue(
        &self,
        ma_url: &str,
        token: &str,
        queue_id: &str,
        position: u64,
    ) -> Result<Value, MaError> {
        if !is_safe_id(queue_id) {
            return Err(MaError::InvalidInput("Некорректный queue_id.".into()));
        }
        self.call(
            ma_url,
            token,
            "player_queues/seek",
            json!({"queue_id": queue_id, "position": position}),
        )
        .await
    }

    /// Enables or disables MA 2.11+ Autoplay on a queue (`player_queues/autoplay`).
    pub async fn set_autoplay(
        &self,
        ma_url: &str,
        token: &str,
        queue_id: &str,
        enabled: bool,
    ) -> Result<Value, MaError> {
        if !is_safe_id(queue_id) {
            return Err(MaError::InvalidInput("Некорректный queue_id.".into()));
        }
        self.call(
            ma_url,
            token,
            "player_queues/autoplay",
            json!({"queue_id": queue_id, "autoplay_enabled": enabled}),
        )
        .await
    }

    pub async fn control(
        &self,
        ma_url: &str,
        token: &str,
        player_id: &str,
        queue_id: &str,
        action: &str,
        volume: Option<i64>,
    ) -> Result<Value, MaError> {
        if !is_safe_id(player_id) || !is_safe_id(queue_id) {
            return Err(MaError::InvalidInput("Некорректный идентификатор плеера.".into()));
        }
        match action {
            "pause" => self.call(ma_url, token, "players/cmd/pause", json!({"player_id": player_id})).await,
            "resume" | "play" => self.call(ma_url, token, "players/cmd/play", json!({"player_id": player_id})).await,
            "stop" => self.call(ma_url, token, "players/cmd/stop", json!({"player_id": player_id})).await,
            "next" => self.call(ma_url, token, "player_queues/next", json!({"queue_id": queue_id})).await,
            "prev" | "previous" => self.call(ma_url, token, "player_queues/previous", json!({"queue_id": queue_id})).await,
            "volume_up" => self.call(ma_url, token, "players/cmd/volume_up", json!({"player_id": player_id})).await,
            "volume_down" => self.call(ma_url, token, "players/cmd/volume_down", json!({"player_id": player_id})).await,
            "volume_set" => {
                let level = volume
                    .ok_or_else(|| MaError::InvalidInput("Укажите уровень громкости от 0 до 100.".into()))?
                    .clamp(0, 100);
                self.call(
                    ma_url,
                    token,
                    "players/cmd/volume_set",
                    json!({"player_id": player_id, "volume_level": level}),
                )
                .await
            }
            _ => Err(MaError::InvalidInput(format!("Неизвестное действие: {action}."))),
        }
    }
}

fn parse_ma_response_value(val: &Value, token: &str) -> Result<Value, MaError> {
    let has_error_code = match val.get("error_code") {
        Some(Value::Number(n)) => n.as_i64() != Some(0),
        Some(Value::String(s)) => {
            let t = s.trim();
            !t.is_empty() && t != "0"
        }
        _ => false,
    };
    let has_error_field = match val.get("error") {
        Some(Value::Null) | None => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(_) => true,
    };
    if has_error_code || has_error_field {
        let raw_msg = val
            .get("details")
            .or_else(|| val.get("error"))
            .map(|d| match d {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_else(|| "ошибка выполнения команды".into());
        let msg = redact_token(&raw_msg, token);
        let msg_lower = msg.to_ascii_lowercase();
        if msg_lower.contains("unauthorized")
            || msg_lower.contains("forbidden")
            || msg_lower.contains("permission_denied")
        {
            return Err(MaError::UserNotPermitted);
        }
        let truncated: String = msg.chars().take(180).collect();
        return Err(MaError::BadResponse(truncated));
    }
    if let Some(result) = val.get("result") {
        return Ok(result.clone());
    }
    Ok(val.clone())
}

fn extract_array(v: Value) -> Vec<Value> {
    if let Some(arr) = v.as_array() {
        return arr.clone();
    }
    if let Some(arr) = v.get("items").and_then(Value::as_array) {
        return arr.clone();
    }
    Vec::new()
}

async fn read_error_detail(resp: &mut reqwest::Response, token: &str) -> Option<String> {
    const MAX_ERR_BYTES: usize = 4096;
    let mut buf: Vec<u8> = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let remaining = MAX_ERR_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= MAX_ERR_BYTES {
            break;
        }
    }
    if buf.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_slice(&buf).ok()?;
    let raw = val
        .get("details")
        .or_else(|| val.get("error"))
        .and_then(Value::as_str)?;
    let cleaned = redact_token(raw.trim(), token);
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.chars().count() > 180 {
        let mut s: String = cleaned.chars().take(179).collect();
        s.push('…');
        Some(s)
    } else {
        Some(cleaned)
    }
}

fn redact_token(msg: &str, token: &str) -> String {
    if token.is_empty() {
        return msg.to_owned();
    }
    msg.replace(token, "[redacted]")
}

fn sanitize_reqwest_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "таймаут".into()
    } else if e.is_connect() {
        "ошибка соединения".into()
    } else {
        "сетевая ошибка".into()
    }
}
