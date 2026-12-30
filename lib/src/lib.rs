//! YaJarvis plugin for Music Assistant 2.11+ with per-voice-profile LLAT selection
//! and direct Sendspin WebSocket playback on the speaker.

pub mod ma;
pub mod sendspin;
pub mod storage;

use ma::{MaClient, MaError, is_safe_id, is_safe_ma_uri, normalize_ma_url, normalize_token};
use sendspin::{HostSink, SendspinWorker, derive_sendspin_url};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use storage::{
    LOCAL_SENDSPIN_ID, MODE_LOCAL_SENDSPIN, MODE_MA_PLAYER, PersistedState,
    discover_voiceprints, load_profile_tokens, load_state, save_profile_tokens, save_state,
};

struct NoopHostSink;

impl HostSink for NoopHostSink {
    fn call(
        &self,
        _method: &'static str,
        _params: Value,
        _timeout: std::time::Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send>> {
        Box::pin(async { Ok(Value::Null) })
    }
}

const MAX_PANEL_MESSAGE_CHARS: usize = 500;
const MAX_PANEL_LABEL_CHARS: usize = 120;
const MAX_PANEL_OPTION_VALUE_CHARS: usize = 512;
const MAX_PANEL_OPTIONS: usize = 100;
const CUSTOM_PROFILE_VALUE: &str = "__custom__";
const VIRTUAL_LIKED_ID: &str = "yajarvis://playlist/liked";

const SYSTEM_PLAYLIST_NAMES: &[&str] = &[
    "500 random tracks (from library)",
    "all favorited tracks",
    "infinite mix (favorites)",
    "infinite mix (library)",
    "random album (from library)",
    "random artist (from library)",
];

const WAVE_PLAYLIST_NAMES: &[&str] = &["my wave", "infinite mix (favorites)"];

#[derive(Debug, Clone)]
pub struct Config {
    pub enabled: bool,
    pub ma_url: String,
    pub default_token: Option<String>,
    /// Legacy setting kept silently for backward compatibility with old `plugins.json`.
    pub default_player_id: String,
    /// Legacy setting kept silently for backward compatibility with old `plugins.json`.
    pub profile_tokens: BTreeMap<String, String>,
    pub wave_seed_limit: usize,
    pub radio_mode_default: bool,
    pub smart_playlist_enabled: bool,
    pub smart_playlist_length: usize,
    pub sendspin_enabled: bool,
    pub sendspin_url: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            ma_url: String::new(),
            default_token: None,
            default_player_id: String::new(),
            profile_tokens: BTreeMap::new(),
            wave_seed_limit: 50,
            radio_mode_default: false,
            smart_playlist_enabled: false,
            smart_playlist_length: 15,
            sendspin_enabled: true,
            sendspin_url: String::new(),
        }
    }
}

impl Config {
    pub fn from_settings(settings: &Map<String, Value>) -> Self {
        let enabled = settings
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let ma_url = settings
            .get("ma_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let default_token = settings
            .get("ma_token")
            .and_then(Value::as_str)
            .and_then(normalize_token);
        let default_player_id = settings
            .get("default_player_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let profile_tokens = settings
            .get("profile_tokens")
            .and_then(Value::as_str)
            .map(parse_profile_tokens)
            .unwrap_or_default();
        let sendspin_enabled = settings
            .get("sendspin_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let sendspin_url = settings
            .get("sendspin_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let wave_seed_limit = settings
            .get("wave_seed_limit")
            .and_then(Value::as_i64)
            .unwrap_or(50)
            .clamp(5, 100) as usize;
        let radio_mode_default = settings
            .get("radio_mode_default")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let smart_playlist_enabled = settings
            .get("smart_playlist_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let smart_playlist_length = settings
            .get("smart_playlist_length")
            .and_then(Value::as_i64)
            .unwrap_or(15)
            .clamp(1, 30) as usize;
        Self {
            enabled,
            ma_url,
            default_token,
            default_player_id,
            profile_tokens,
            wave_seed_limit,
            radio_mode_default,
            smart_playlist_enabled,
            smart_playlist_length,
            sendspin_enabled,
            sendspin_url,
        }
    }

    /// Resolves token for the active biometry speaker ID (preferred) or assistant profile ID.
    /// Returns `(token, is_personal)` — personal tokens are never silently downgraded on 401/403.
    pub fn token_for_profile(&self, profile_id: Option<&str>) -> Option<(String, bool)> {
        self.token_for_identity(None, profile_id)
    }

    pub fn token_for_identity(
        &self,
        speaker_id: Option<&str>,
        profile_id: Option<&str>,
    ) -> Option<(String, bool)> {
        if let Some(sid) = speaker_id.map(str::trim).filter(|s| !s.is_empty())
            && let Some(tok) = self.profile_tokens.get(sid)
        {
            return Some((tok.clone(), true));
        }
        if let Some(pid) = profile_id.map(str::trim).filter(|s| !s.is_empty())
            && let Some(tok) = self.profile_tokens.get(pid)
        {
            return Some((tok.clone(), true));
        }
        self.default_token.clone().map(|t| (t, false))
    }
}

/// Parses `profile_tokens` from either JSON object (`{"p1":"tok"}`) or lines (`p1=tok`).
pub fn parse_profile_tokens(raw: &str) -> BTreeMap<String, String> {
    let trimmed = raw.trim();
    let mut out = BTreeMap::new();
    if trimmed.is_empty() {
        return out;
    }
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
            for (k, v) in map {
                let key = k.trim();
                if !key.is_empty()
                    && let Some(tok) = v.as_str().and_then(normalize_token)
                {
                    out.insert(key.to_owned(), tok);
                }
            }
        }
        return out;
    }
    for line in trimmed.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let Some((k, v)) = l.split_once('=').or_else(|| l.split_once(':')) else {
            continue;
        };
        let key = k.trim();
        if !key.is_empty()
            && let Some(tok) = normalize_token(v)
        {
            out.insert(key.to_owned(), tok);
        }
    }
    out
}

#[derive(Debug, Clone, Default)]
struct QueueTrackInfo {
    id: String,
    title: String,
    author: String,
    art: String,
    pos: f64,
    dur: Option<f64>,
    state: String,
    liked: bool,
    queue_id: String,
    current_index: Option<usize>,
}

impl QueueTrackInfo {
    fn status_text(&self) -> String {
        if self.title.is_empty() {
            "Music Assistant".to_owned()
        } else if self.author.is_empty() {
            self.title.clone()
        } else {
            format!("{} — {}", self.author, self.title)
        }
    }

    fn to_track_json(&self) -> Value {
        let mut obj = json!({
            "ID": self.id,
            "Title": self.title,
            "Author": self.author,
            "Art": self.art,
            "Thumb": self.art,
        });
        if let Some(d) = self.dur {
            obj["Dur"] = json!(d);
            obj["Duration"] = json!(d);
        }
        obj
    }
}

pub struct MusicAssistantPlugin {
    config: Arc<RwLock<Config>>,
    active_speaker: Arc<RwLock<Option<String>>>,
    active_profile: Arc<RwLock<Option<String>>>,
    client: MaClient,
    data_dir: PathBuf,
    state_lock: Mutex<()>,
    pending_bind_profile: Mutex<Option<String>>,
    sendspin: Arc<SendspinWorker>,
    sendspin_client_id: String,
    last_track: Arc<RwLock<Option<QueueTrackInfo>>>,
}

impl MusicAssistantPlugin {
    pub fn new(settings: &Map<String, Value>) -> Self {
        let data_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::new_with_data_dir(settings, data_dir)
    }

    pub fn new_with_data_dir(settings: &Map<String, Value>, data_dir: PathBuf) -> Self {
        Self::new_with_data_dir_and_host(settings, data_dir, Arc::new(NoopHostSink))
    }

    pub fn new_with_data_dir_and_host(
        settings: &Map<String, Value>,
        data_dir: PathBuf,
        host: Arc<dyn HostSink>,
    ) -> Self {
        let cfg = Config::from_settings(settings);
        let state_path = data_dir.join("state.json");
        let mut state = load_state(&state_path);
        if storage::ensure_sendspin_client_id(&mut state) {
            if let Err(e) = save_state(&state_path, &state) {
                eprintln!("music-assistant: failed to save sendspin_client_id: {e}");
            }
        }
        let sendspin_client_id = state.sendspin_client_id.clone();
        let last_track: Arc<RwLock<Option<QueueTrackInfo>>> = Arc::new(RwLock::new(None));
        let sendspin = Arc::new(SendspinWorker::new(host));
        {
            let cache = last_track.clone();
            sendspin.set_state_builder(Arc::new(move |playing_now| {
                let info = cache.read().unwrap_or_else(|e| e.into_inner()).clone();
                // Preserve paused state when Sendspin sends `stream/end` after a pause
                // so YaJarvis core's `resume_if_voice_paused()` keeps `st.active && st.paused`.
                let paused = !playing_now && info.as_ref().is_some_and(|i| i.state == "paused");
                build_remote_state(playing_now, paused, info.as_ref())
            }));
        }
        let plugin = Self {
            config: Arc::new(RwLock::new(cfg)),
            active_speaker: Arc::new(RwLock::new(None)),
            active_profile: Arc::new(RwLock::new(None)),
            client: MaClient::new(),
            data_dir,
            state_lock: Mutex::new(()),
            pending_bind_profile: Mutex::new(None),
            sendspin,
            sendspin_client_id,
            last_track,
        };
        plugin.sync_sendspin();
        plugin
    }

    pub fn sendspin_worker(&self) -> Arc<SendspinWorker> {
        self.sendspin.clone()
    }

    pub fn sendspin_client_id(&self) -> &str {
        &self.sendspin_client_id
    }

    fn sync_sendspin(&self) {
        let cfg = self.current_config();
        if !cfg.enabled || !cfg.sendspin_enabled {
            self.sendspin.stop();
            return;
        }
        let Ok(url) = derive_sendspin_url(&cfg.ma_url, &cfg.sendspin_url) else {
            self.sendspin.stop();
            return;
        };
        let name = format!("YaJarvis ({})", self.sendspin_client_id);
        self.sendspin
            .configure(true, url, self.sendspin_client_id.clone(), name);
    }

    pub fn stop(&self) {
        self.sendspin.stop();
    }

    pub fn state_path(&self) -> PathBuf {
        self.data_dir.join("state.json")
    }

    pub fn profile_tokens_path(&self) -> PathBuf {
        self.data_dir.join("profile_tokens.json")
    }

    pub fn configure(&self, settings: &Map<String, Value>) {
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = Config::from_settings(settings);
        self.sync_sendspin();
    }

    /// Flat tool definitions required by YaJarvis (no nested `"function"` key!).
    pub fn tools(&self) -> Vec<Value> {
        let cfg = self.current_config();
        let mut tools = vec![
            json!({
                "type": "function",
                "name": "ma_players",
                "description": "Показать список плееров Music Assistant и что сейчас играет.",
                "parameters": {
                    "type": "object",
                    "properties": {}
                }
            }),
            json!({
                "type": "function",
                "name": "ma_search",
                "description": "Поиск треков, исполнителей, альбомов, плейлистов или радио в Music Assistant.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Название трека, артиста, альбома или плейлиста." },
                        "media_type": {
                            "type": "string",
                            "enum": ["track", "artist", "album", "playlist", "radio"],
                            "description": "Тип медиа. Если не указан, ищет по всем основным типам."
                        }
                    },
                    "required": ["query"]
                }
            }),
            json!({
                "type": "function",
                "name": "ma_play",
                "description": "Найти и включить музыку в Music Assistant (трек, артист, альбом, плейлист или радио).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Что включить." },
                        "media_type": {
                            "type": "string",
                            "enum": ["track", "artist", "album", "playlist", "radio"]
                        },
                        "player_id": { "type": "string", "description": "ID плеера или имя комнаты (необязательно)." },
                        "radio_mode": { "type": "boolean", "description": "Продолжать похожей музыкой после выбора." }
                    },
                    "required": ["query"]
                }
            }),
            json!({
                "type": "function",
                "name": "ma_control",
                "description": "Управление воспроизведением Music Assistant: пауза, продолжить, стоп, следующий, предыдущий, громкость.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["pause", "resume", "stop", "next", "prev", "volume_up", "volume_down", "volume_set"]
                        },
                        "volume": { "type": "integer", "minimum": 0, "maximum": 100 },
                        "player_id": { "type": "string" }
                    },
                    "required": ["action"]
                }
            }),
            json!({
                "type": "function",
                "name": "ma_playlists",
                "description": "Показать плейлисты текущего пользователя в библиотеке Music Assistant.",
                "parameters": {
                    "type": "object",
                    "properties": {}
                }
            }),
            json!({
                "type": "function",
                "name": "ma_playlist_add",
                "description": "Добавить текущий играющий трек в плейлист библиотеки Music Assistant текущего пользователя.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "playlist": { "type": "string", "description": "Название плейлиста." },
                        "player_id": { "type": "string" }
                    },
                    "required": ["playlist"]
                }
            }),
            json!({
                "type": "function",
                "name": "ma_playlist_remove",
                "description": "Удалить текущий играющий трек из плейлиста библиотеки Music Assistant текущего пользователя.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "playlist": { "type": "string", "description": "Название плейлиста." },
                        "player_id": { "type": "string" }
                    },
                    "required": ["playlist"]
                }
            }),
            json!({
                "type": "function",
                "name": "ma_like",
                "description": "Добавить текущий играющий трек в избранное Music Assistant для текущего пользователя.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "player_id": { "type": "string" }
                    }
                }
            }),
            json!({
                "type": "function",
                "name": "ma_dislike",
                "description": "Поставить дизлайк («дизлайк», «не нравится», «убери это», «больше не включай») текущему играющему треку в Music Assistant для текущего пользователя и переключить на следующий.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "player_id": { "type": "string" },
                        "skip": { "type": "boolean", "description": "Переключить на следующий трек (по умолчанию true)." }
                    }
                }
            }),
            json!({
                "type": "function",
                "name": "ma_wave",
                "description": "Включить аналог «Моей волны» в Music Assistant на основе избранного и истории текущего пользователя.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "player_id": { "type": "string" }
                    }
                }
            }),
        ];
        if cfg.smart_playlist_enabled {
            tools.push(json!({
                "type": "function",
                "name": "ma_smart_playlist",
                "description": format!(
                    "Сформировать и включить умный плейлист в Music Assistant по описанию настроения или темы (например, «лёгкая электронная музыка для душевных разговоров»). Предложи до {} реальных треков (artist и title); плагин проверит их наличие в MA, при необходимости поищет в локальной медиатеке и запустит подтверждённые.",
                    cfg.smart_playlist_length
                ),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "tracks": {
                            "type": "array",
                            "description": "Список предлагаемых треков в порядке воспроизведения.",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "artist": { "type": "string" },
                                    "title": { "type": "string" }
                                },
                                "required": ["artist", "title"]
                            }
                        },
                        "queue": { "type": "boolean", "description": "Добавить в конец очереди вместо замены (по умолчанию false)." },
                        "shuffle": { "type": "boolean", "description": "Перемешать подтверждённые треки." },
                        "player_id": { "type": "string" }
                    },
                    "required": ["tracks"]
                }
            }));
        }
        tools
    }

    pub fn on_event(&self, ev: &Value) {
        let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
        if let Some(sp_val) = ev.get("speaker") {
            if let Some(sp_obj) = sp_val.as_object() {
                let confident = sp_obj
                    .get("confident")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let sid = sp_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if confident && let Some(id) = sid {
                    *self.active_speaker.write().unwrap_or_else(|e| e.into_inner()) =
                        Some(id.to_owned());
                    if let Err(e) = self.record_seen_profile(id) {
                        eprintln!("music-assistant: failed to save seen speaker: {e}");
                    }
                } else {
                    *self.active_speaker.write().unwrap_or_else(|e| e.into_inner()) = None;
                }
            } else if sp_val.is_null() {
                *self.active_speaker.write().unwrap_or_else(|e| e.into_inner()) = None;
            }
        } else if ev_type == "dialog.ended" {
            *self.active_speaker.write().unwrap_or_else(|e| e.into_inner()) = None;
        }
        if let Some(profile) = ev.get("profile").and_then(Value::as_str) {
            let trimmed = profile.trim();
            if !trimmed.is_empty() {
                *self.active_profile.write().unwrap_or_else(|e| e.into_inner()) =
                    Some(trimmed.to_owned());
            }
        }
    }

    fn record_seen_profile(&self, profile: &str) -> Result<(), String> {
        let _guard = self.state_lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.state_path();
        let mut state = load_state(&path);
        if state.seen_profiles.insert(profile.to_owned()) {
            save_state(&path, &state)?;
        }
        Ok(())
    }

    fn update_state<F>(&self, mutate: F) -> Result<(), String>
    where
        F: FnOnce(&mut PersistedState),
    {
        let _guard = self.state_lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.state_path();
        let mut state = load_state(&path);
        mutate(&mut state);
        save_state(&path, &state)
    }

    fn current_config(&self) -> Config {
        self.config.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn merged_profile_tokens_for(&self, cfg: &Config) -> BTreeMap<String, String> {
        let mut merged = cfg.profile_tokens.clone();
        for (pid, tok) in load_profile_tokens(&self.profile_tokens_path()) {
            merged.insert(pid, tok);
        }
        merged
    }

    fn set_pending_bind(&self, value: Option<String>) {
        *self.pending_bind_profile.lock().unwrap_or_else(|e| e.into_inner()) = value;
    }

    fn take_pending_bind(&self) -> Option<String> {
        self.pending_bind_profile
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Handles `panel.action` requests: `{ action, step, value }`.
    pub async fn handle_panel_action(&self, req: &Value) -> Result<Value, String> {
        let action = req.get("action").and_then(Value::as_str).unwrap_or("").trim();
        let step = req.get("step").and_then(Value::as_str).unwrap_or("").trim();
        let value = req.get("value").and_then(Value::as_str).unwrap_or("").trim();
        if value.len() > 1024 {
            return Ok(panel_message("Слишком длинное значение."));
        }
        match action {
            "select-player" => self.panel_select_player(step, value).await,
            "bind-user" => self.panel_bind_user(step, value).await,
            "list-bindings" => self.panel_list_bindings(),
            "unbind-user" => self.panel_unbind_user(step, value),
            _ => Err(format!("Неизвестное действие панели: {action}")),
        }
    }

    async fn panel_select_player(&self, step: &str, value: &str) -> Result<Value, String> {
        match step {
            "" => {
                let (ma_url, token, is_personal, _cfg) = self.resolve_auth()?;
                let players = self
                    .client
                    .players_all(&ma_url, &token)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                let mut options = vec![json!({
                    "value": LOCAL_SENDSPIN_ID,
                    "label": "Эта колонка (Sendspin)",
                })];
                for p in &players {
                    let Some(pid) = p.get("player_id").and_then(Value::as_str) else {
                        continue;
                    };
                    if !is_safe_id(pid) {
                        continue;
                    }
                    let name = p
                        .get("display_name")
                        .or_else(|| p.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or(pid)
                        .trim();
                    let available = p.get("available").and_then(Value::as_bool).unwrap_or(true);
                    let label = if available {
                        name.to_owned()
                    } else {
                        format!("{name} (недоступен)")
                    };
                    if let Some(opt) = panel_option(pid, &label) {
                        options.push(opt);
                    }
                    if options.len() >= MAX_PANEL_OPTIONS {
                        break;
                    }
                }
                Ok(panel_select_prompt(
                    "pick",
                    "Выберите плеер по умолчанию",
                    options,
                ))
            }
            "pick" => {
                if value.is_empty() {
                    return Ok(panel_message("Плеер не выбран. Нажмите кнопку ещё раз."));
                }
                if value == LOCAL_SENDSPIN_ID {
                    self.update_state(|st| {
                        st.selected_player_id = LOCAL_SENDSPIN_ID.to_owned();
                        st.selected_player_name = "Эта колонка (Sendspin)".to_owned();
                        st.player_mode = MODE_LOCAL_SENDSPIN.to_owned();
                    })?;
                    return Ok(panel_message(
                        "Плеер по умолчанию: Эта колонка (Sendspin). Выбор сохранён.",
                    ));
                }
                if !is_safe_id(value) {
                    return Ok(panel_message("Некорректный идентификатор плеера."));
                }
                let (ma_url, token, is_personal, _cfg) = self.resolve_auth()?;
                let players = self
                    .client
                    .players_all(&ma_url, &token)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                let Some(p) = players
                    .iter()
                    .find(|p| p.get("player_id").and_then(Value::as_str) == Some(value))
                else {
                    return Ok(panel_message(format!(
                        "Плеер «{value}» не найден в Music Assistant."
                    )));
                };
                let name = p
                    .get("display_name")
                    .or_else(|| p.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or(value)
                    .trim()
                    .to_owned();
                let name_for_msg = name.clone();
                self.update_state(|st| {
                    st.selected_player_id = value.to_owned();
                    st.selected_player_name = name;
                    st.player_mode = MODE_MA_PLAYER.to_owned();
                })?;
                Ok(panel_message(format!(
                    "Плеер по умолчанию сохранён: {name_for_msg}."
                )))
            }
            _ => Ok(panel_message("Неизвестный шаг выбора плеера.")),
        }
    }

    async fn ma_users_hint(&self) -> String {
        let Ok((ma_url, token, _is_personal, _cfg)) = self.resolve_auth() else {
            return String::new();
        };
        let Ok(users) = self.client.auth_users(&ma_url, &token).await else {
            return String::new();
        };
        let mut names: Vec<String> = Vec::new();
        for u in users.iter().take(6) {
            let Some(name) = ["display_name", "displayname", "name", "username"]
                .iter()
                .find_map(|k| u.get(*k).and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if !names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
                names.push(name.to_owned());
            }
        }
        names.join(", ")
    }

    async fn panel_bind_user(&self, step: &str, value: &str) -> Result<Value, String> {
        match step {
            "" => {
                let cfg = self.current_config();
                let merged = self.merged_profile_tokens_for(&cfg);
                let state = load_state(&self.state_path());
                let voiceprints = discover_voiceprints(&self.data_dir);
                let mut vp_names = BTreeMap::<String, String>::new();
                let mut candidates: BTreeSet<String> = BTreeSet::new();
                for vp in &voiceprints {
                    if is_safe_id(&vp.id) {
                        vp_names.insert(vp.id.clone(), vp.name.clone());
                        candidates.insert(vp.id.clone());
                    }
                }
                for k in &state.seen_profiles {
                    if is_safe_id(k) {
                        candidates.insert(k.clone());
                    }
                }
                for k in merged.keys() {
                    if is_safe_id(k) {
                        candidates.insert(k.clone());
                    }
                }
                let ma_hint = self.ma_users_hint().await;
                let mut options = Vec::new();
                for id in &candidates {
                    let base = vp_names.get(id).cloned().unwrap_or_else(|| id.clone());
                    let label = if merged.contains_key(id) {
                        format!("{base} [привязан]")
                    } else {
                        base
                    };
                    if let Some(opt) = panel_option(id, &label) {
                        options.push(opt);
                    }
                    if options.len() >= MAX_PANEL_OPTIONS - 1 {
                        break;
                    }
                }
                if let Some(opt) = panel_option(CUSTOM_PROFILE_VALUE, "Ввести ID пользователя вручную") {
                    options.push(opt);
                }
                let mut label = if voiceprints.is_empty() {
                    "Нет записей биометрии — добавьте голос или введите ID вручную".to_owned()
                } else {
                    "Выберите пользователя (биометрия) для привязки токена MA".to_owned()
                };
                if !ma_hint.is_empty() {
                    label.push_str(&format!(" (в MA: {ma_hint})"));
                }
                Ok(panel_select_prompt("pick-profile", &label, options))
            }
            "pick-profile" => {
                if value.is_empty() {
                    return Ok(panel_message("Профиль не выбран."));
                }
                if value == CUSTOM_PROFILE_VALUE {
                    return Ok(panel_input_prompt(
                        "custom-profile",
                        "text",
                        "Введите profile_id из YaJarvis (например, p1e4c1374)",
                    ));
                }
                if !is_safe_id(value) {
                    return Ok(panel_message("Некорректный profile_id."));
                }
                self.set_pending_bind(Some(value.to_owned()));
                Ok(panel_input_prompt(
                    "enter-token",
                    "password",
                    &format!("Введите LLAT токен Music Assistant для профиля {value}"),
                ))
            }
            "custom-profile" => {
                if value == CUSTOM_PROFILE_VALUE || !is_safe_id(value) {
                    return Ok(panel_message(
                        "Некорректный profile_id. Используйте буквы, цифры, дефис или подчёркивание без пробелов.",
                    ));
                }
                self.set_pending_bind(Some(value.to_owned()));
                Ok(panel_input_prompt(
                    "enter-token",
                    "password",
                    &format!("Введите LLAT токен Music Assistant для профиля {value}"),
                ))
            }
            "enter-token" => {
                let Some(profile) = self.take_pending_bind() else {
                    return Ok(panel_message("Сначала выберите профиль для привязки."));
                };
                let Some(tok) = normalize_token(value) else {
                    self.set_pending_bind(Some(profile.clone()));
                    let prompt = panel_input_prompt(
                        "enter-token",
                        "password",
                        &format!("Введите LLAT токен Music Assistant для профиля {profile}"),
                    );
                    return Ok(panel_message_with_prompt(
                        "Токен пустой или содержит недопустимые символы. Попробуйте ещё раз.",
                        prompt,
                    ));
                };
                let (path, display) = {
                    let _guard = self.state_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let path = self.profile_tokens_path();
                    let mut tokens = load_profile_tokens(&path);
                    tokens.insert(profile.clone(), tok);
                    save_profile_tokens(&path, &tokens)?;
                    let display = discover_voiceprints(&self.data_dir)
                        .into_iter()
                        .find(|vp| vp.id == profile)
                        .map(|vp| format!("{} ({})", vp.name, vp.id))
                        .unwrap_or_else(|| profile.clone());
                    (path, display)
                };
                let _ = path;
                Ok(panel_message(format!(
                    "Привязал {display} к Music Assistant. Токен сохранён в защищённом виде."
                )))
            }
            _ => Ok(panel_message("Неизвестный шаг привязки пользователя.")),
        }
    }

    fn panel_list_bindings(&self) -> Result<Value, String> {
        let cfg = self.current_config();
        let merged = self.merged_profile_tokens_for(&cfg);
        if merged.is_empty() {
            return Ok(panel_message("Привязанные пользователи Music Assistant не найдены."));
        }
        let vp_names: BTreeMap<String, String> = discover_voiceprints(&self.data_dir)
            .into_iter()
            .map(|vp| (vp.id, vp.name))
            .collect();
        let labels: Vec<String> = merged
            .keys()
            .map(|k| match vp_names.get(k) {
                Some(name) => format!("{name} ({k})"),
                None => k.clone(),
            })
            .collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        Ok(panel_message(format_bounded_list(
            "Привязанные пользователи Music Assistant",
            &refs,
        )))
    }

    fn panel_unbind_user(&self, step: &str, value: &str) -> Result<Value, String> {
        match step {
            "" => {
                let cfg = self.current_config();
                let file_tokens = load_profile_tokens(&self.profile_tokens_path());
                let merged = self.merged_profile_tokens_for(&cfg);
                if merged.is_empty() {
                    return Ok(panel_message("Нет привязанных пользователей для удаления."));
                }
                let vp_names: BTreeMap<String, String> = discover_voiceprints(&self.data_dir)
                    .into_iter()
                    .map(|vp| (vp.id, vp.name))
                    .collect();
                let mut options = Vec::new();
                for pid in merged.keys() {
                    if !is_safe_id(pid) {
                        continue;
                    }
                    let base = match vp_names.get(pid) {
                        Some(name) => format!("{name} ({pid})"),
                        None => pid.clone(),
                    };
                    let label = if file_tokens.contains_key(pid) {
                        base
                    } else {
                        format!("{base} (из настроек плагина)")
                    };
                    if let Some(opt) = panel_option(pid, &label) {
                        options.push(opt);
                    }
                    if options.len() >= MAX_PANEL_OPTIONS {
                        break;
                    }
                }
                if options.is_empty() {
                    return Ok(panel_message("Нет подходящих привязок для удаления."));
                }
                Ok(panel_select_prompt(
                    "pick",
                    "Выберите профиль для удаления привязки",
                    options,
                ))
            }
            "pick" | "unbind_pick" => {
                if value.is_empty() {
                    return Ok(panel_message("Профиль не выбран."));
                }
                if !is_safe_id(value) {
                    return Ok(panel_message("Некорректный profile_id."));
                }
                let path = self.profile_tokens_path();
                let mut file_tokens = load_profile_tokens(&path);
                let cfg = self.current_config();
                if file_tokens.remove(value).is_some() {
                    save_profile_tokens(&path, &file_tokens)?;
                    if cfg.profile_tokens.contains_key(value) {
                        return Ok(panel_message(format!(
                            "Удалил привязку {value} из файла плагина, но профиль ещё задан в настройках profile_tokens — удалите его в настройках."
                        )));
                    }
                    return Ok(panel_message(format!("Удалил привязку профиля {value}.")));
                }
                if cfg.profile_tokens.contains_key(value) {
                    return Ok(panel_message(format!(
                        "Профиль {value} задан в настройках плагина (profile_tokens). Удалите его в настройках плагина."
                    )));
                }
                Ok(panel_message(format!("Привязка для профиля {value} не найдена.")))
            }
            _ => Ok(panel_message("Неизвестный шаг удаления привязки.")),
        }
    }

    pub async fn handle_command(&self, raw_text: &str) -> Option<String> {
        let text = raw_text.trim().to_lowercase().replace('ё', "е");
        // Handle garbled wake word prefixes like "жариш дизлайк".
        let words: Vec<&str> = text.split_whitespace().collect();
        if (words.len() == 1 && words[0].trim_matches(|c: char| !c.is_alphanumeric()) == "дизлайк")
            || (words.len() == 2 && words[1].trim_matches(|c: char| !c.is_alphanumeric()) == "дизлайк")
        {
            return Some(match self.tool_dislike(&json!({})).await {
                Ok(s) => s,
                Err(e) => e,
            });
        }
        let action = match text.as_str() {
            "ма волна" | "включи волну в music assistant" | "моя волна в ма" => {
                return Some(match self.tool_wave(&json!({})).await {
                    Ok(s) => s,
                    Err(e) => e,
                });
            }
            "ма пауза" => "pause",
            "ма продолжи" | "ма играй" => "resume",
            "ма стоп" => "stop",
            "ма дальше" | "ма следующий" => "next",
            "ма назад" | "ма предыдущий" => "prev",
            "ма лайк" => {
                return Some(match self.tool_like(&json!({})).await {
                    Ok(s) => s,
                    Err(e) => e,
                });
            }
            "ма дизлайк"
            | "ма не нравится"
            | "дизлайк в ма"
            | "дизлайк"
            | "поставь дизлайк"
            | "не нравится"
            | "мне не нравится" => {
                return Some(match self.tool_dislike(&json!({})).await {
                    Ok(s) => s,
                    Err(e) => e,
                });
            }
            _ => return None,
        };
        Some(match self.tool_control(&json!({"action": action})).await {
            Ok(s) => s,
            Err(e) => e,
        })
    }

    pub fn handle_volume(&self, params: &Value) {
        if let Some(v) = params.get("v").and_then(Value::as_f64) {
            self.sendspin.set_volume_gain(v as f32);
        }
    }

    /// Core `music` RPC dispatcher: `{ op, args }`.
    pub async fn handle_music_rpc(&self, params: &Value) -> Result<Value, String> {
        let op = params.get("op").and_then(Value::as_str).unwrap_or("state");
        let args = params.get("args").unwrap_or(&Value::Null);
        match op {
            "state" => Ok(json!({"state": self.music_state_json()})),
            "snapshot" => Ok(self.music_snapshot_json().await),
            "pause" => {
                if self.tool_control(&json!({"action": "pause"})).await.is_ok() {
                    if let Some(ref mut cur) = *self.last_track.write().unwrap_or_else(|e| e.into_inner()) {
                        cur.state = "paused".to_owned();
                    }
                    return Ok(json!({"state": self.music_state_json_with_hint(false)}));
                }
                self.refresh_track_cache().await;
                Ok(json!({"state": self.music_state_json()}))
            }
            "resume" => {
                if self.tool_control(&json!({"action": "resume"})).await.is_ok() {
                    if let Some(ref mut cur) = *self.last_track.write().unwrap_or_else(|e| e.into_inner()) {
                        cur.state = "playing".to_owned();
                    }
                    return Ok(json!({"state": self.music_state_json_with_hint(true)}));
                }
                self.refresh_track_cache().await;
                Ok(json!({"state": self.music_state_json()}))
            }
            "stop" => {
                let _ = self.tool_control(&json!({"action": "stop"})).await;
                *self.last_track.write().unwrap_or_else(|e| e.into_inner()) = None;
                Ok(json!({"state": build_remote_state(false, false, None)}))
            }
            "next" => {
                let _ = self.tool_control(&json!({"action": "next"})).await;
                self.refresh_track_cache().await;
                Ok(json!({"state": self.music_state_json()}))
            }
            "prev" | "previous" => {
                let _ = self.tool_control(&json!({"action": "prev"})).await;
                self.refresh_track_cache().await;
                Ok(json!({"state": self.music_state_json()}))
            }
            "play" => {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let res = if is_generic_music_query(query) {
                    let mut wave_args = json!({});
                    if let Some(pid) = args.get("player_id").and_then(Value::as_str) {
                        wave_args["player_id"] = json!(pid);
                    }
                    self.tool_wave(&wave_args).await.map(|reply| (reply, Value::Null))
                } else {
                    let mut play_args = json!({"query": query});
                    if let Some(pid) = args.get("player_id").and_then(Value::as_str) {
                        play_args["player_id"] = json!(pid);
                    }
                    self.tool_play_structured(&play_args).await
                };
                match res {
                    Ok((reply, item_val)) => {
                        let cached = self.refresh_track_cache().await;
                        let st = self.music_state_json_with_hint(true);
                        let value = if item_val.is_object() {
                            item_val
                        } else if let Some(ref tr) = cached {
                            let t = tr.to_track_json();
                            json!({
                                "ID": tr.id,
                                "Title": tr.title,
                                "Author": tr.author,
                                "track": t,
                            })
                        } else {
                            json!(reply)
                        };
                        Ok(json!({"state": st, "value": value}))
                    }
                    Err(e) => Ok(json!({"error": e, "state": self.music_state_json()})),
                }
            }
            "play_id" => {
                let uri = args
                    .get("id")
                    .or_else(|| args.get("query"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if !is_safe_ma_uri(&uri) {
                    return Ok(json!({"error": "Некорректный URI трека.", "state": self.music_state_json()}));
                }
                let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
                let (_, queue_id) = self
                    .resolve_player(
                        &ma_url,
                        &token,
                        is_personal,
                        &cfg,
                        args.get("player_id").and_then(Value::as_str),
                    )
                    .await?;
                self.client
                    .play_media(&ma_url, &token, &queue_id, &[uri], "replace", false)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                if cfg.radio_mode_default {
                    let _ = self
                        .client
                        .set_autoplay(&ma_url, &token, &queue_id, true)
                        .await;
                }
                self.refresh_track_cache().await;
                Ok(json!({"state": self.music_state_json_with_hint(true)}))
            }
            "queue_play" => {
                let rel_idx = args.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
                let (player_id, queue_id) = self
                    .resolve_player(
                        &ma_url,
                        &token,
                        is_personal,
                        &cfg,
                        args.get("player_id").and_then(Value::as_str),
                    )
                    .await?;
                let q = self
                    .client
                    .active_queue(&ma_url, &token, &player_id)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                let base_idx = q
                    .get("current_index")
                    .and_then(Value::as_u64)
                    .map(|i| i as usize)
                    .unwrap_or(0);
                let target_qid = q
                    .get("queue_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty() && is_safe_id(s))
                    .unwrap_or(&queue_id)
                    .to_owned();
                self.client
                    .play_queue_index(&ma_url, &token, &target_qid, base_idx + 1 + rel_idx)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                self.refresh_track_cache().await;
                Ok(json!({"state": self.music_state_json_with_hint(true)}))
            }
            "queue_move" => {
                let from = args
                    .get("index")
                    .or_else(|| args.get("from"))
                    .and_then(Value::as_u64)
                    .ok_or_else(|| "Неверная исходная позиция в очереди.".to_owned())?
                    as usize;
                let to = args
                    .get("to")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| "Неверная целевая позиция в очереди.".to_owned())?
                    as usize;
                let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
                let (player_id, queue_id) = self
                    .resolve_player(
                        &ma_url,
                        &token,
                        is_personal,
                        &cfg,
                        args.get("player_id").and_then(Value::as_str),
                    )
                    .await?;
                let q = self
                    .client
                    .active_queue(&ma_url, &token, &player_id)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                let base_idx = q
                    .get("current_index")
                    .and_then(Value::as_u64)
                    .map(|i| i as usize)
                    .unwrap_or(0);
                let target_qid = q
                    .get("queue_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty() && is_safe_id(s))
                    .unwrap_or(&queue_id)
                    .to_owned();
                let items = self
                    .client
                    .queue_items(&ma_url, &token, &target_qid, base_idx + 1, 50)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                let item = items
                    .get(from)
                    .ok_or_else(|| "Очередь изменилась, обновите список.".to_owned())?;
                if to >= items.len() {
                    return Err("Целевая позиция за пределами очереди.".into());
                }
                let qid_item = item
                    .get("queue_item_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| is_safe_id(s))
                    .ok_or_else(|| "У элемента очереди отсутствует queue_item_id.".to_owned())?;
                let item_uri = item
                    .get("media_item")
                    .and_then(|m| m.get("uri"))
                    .or_else(|| item.get("uri"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(exp) = args
                    .get("expected")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && exp != qid_item
                    && exp != item_uri
                {
                    return Err("Очередь изменилась, обновите список.".into());
                }
                if from != to {
                    let shift = to as i64 - from as i64;
                    self.client
                        .move_queue_item(&ma_url, &token, &target_qid, qid_item, shift)
                        .await
                        .map_err(|e| map_auth_error(e, is_personal))?;
                }
                Ok(self.music_snapshot_json().await)
            }
            "unqueue" => {
                let rel_idx = args.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
                let (player_id, queue_id) = self
                    .resolve_player(
                        &ma_url,
                        &token,
                        is_personal,
                        &cfg,
                        args.get("player_id").and_then(Value::as_str),
                    )
                    .await?;
                let q = self
                    .client
                    .active_queue(&ma_url, &token, &player_id)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                let base_idx = q
                    .get("current_index")
                    .and_then(Value::as_u64)
                    .map(|i| i as usize)
                    .unwrap_or(0);
                let target_qid = q
                    .get("queue_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty() && is_safe_id(s))
                    .unwrap_or(&queue_id)
                    .to_owned();
                self.client
                    .delete_queue_item(&ma_url, &token, &target_qid, base_idx + 1 + rel_idx)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                self.refresh_track_cache().await;
                Ok(json!({"state": self.music_state_json()}))
            }
            "seek" => {
                let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
                let (player_id, queue_id) = self
                    .resolve_player(
                        &ma_url,
                        &token,
                        is_personal,
                        &cfg,
                        args.get("player_id").and_then(Value::as_str),
                    )
                    .await?;
                let q = self
                    .client
                    .active_queue(&ma_url, &token, &player_id)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                let target_qid = q
                    .get("queue_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty() && is_safe_id(s))
                    .unwrap_or(&queue_id)
                    .to_owned();
                let cur_pos = q
                    .get("elapsed_time")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let dur = q
                    .get("current_item")
                    .and_then(|c| c.get("duration"))
                    .and_then(Value::as_f64)
                    .filter(|d| *d > 0.0);
                let abs = args.get("abs").and_then(Value::as_bool).unwrap_or(true);
                let raw_target = if let Some(delta) = args.get("delta").and_then(Value::as_f64).filter(|x| x.is_finite()) {
                    if abs { delta } else { cur_pos + delta }
                } else if let Some(pos) = args
                    .get("position")
                    .or_else(|| args.get("pos"))
                    .and_then(Value::as_f64)
                    .filter(|x| x.is_finite())
                {
                    pos
                } else {
                    return Err("Неверная позиция перемотки.".into());
                };
                let clamped = match dur {
                    Some(d) => raw_target.clamp(0.0, d),
                    None => raw_target.max(0.0),
                };
                self.client
                    .seek_queue(&ma_url, &token, &target_qid, clamped.round() as u64)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                self.sendspin.flush();
                self.refresh_track_cache().await;
                Ok(json!({"state": self.music_state_json()}))
            }
            "like" => {
                let desired = args.get("liked").and_then(Value::as_bool).unwrap_or(true);
                let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
                let (player_id, _) = self
                    .resolve_player(
                        &ma_url,
                        &token,
                        is_personal,
                        &cfg,
                        args.get("player_id").and_then(Value::as_str),
                    )
                    .await?;
                let (uri, title, _, _) = self
                    .current_track(&ma_url, &token, is_personal, &player_id)
                    .await?;
                // Heart toggle off clears favorite state (`None`) instead of recording a dislike.
                let fav_state = if desired { Some(true) } else { None };
                self.client
                    .set_favorite(&ma_url, &token, &uri, fav_state)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                if let Some(ref mut cur) = *self.last_track.write().unwrap_or_else(|e| e.into_inner()) {
                    if cur.id == uri {
                        cur.liked = desired;
                    }
                }
                let reply = if desired {
                    format!("Добавил «{title}» в избранное.")
                } else {
                    format!("Убрал «{title}» из избранного.")
                };
                Ok(json!({"value": reply, "liked": desired, "state": self.music_state_json()}))
            }
            "dislike" => {
                let reply = self.tool_dislike(args).await?;
                self.refresh_track_cache().await;
                Ok(json!({"value": reply, "state": self.music_state_json()}))
            }
            "search" => {
                let query = args
                    .get("query")
                    .or_else(|| args.get("q"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if query.is_empty() {
                    return Ok(json!({"value": {"items": []}, "state": self.music_state_json()}));
                }
                let (ma_url, token, is_personal, _) = self.resolve_auth()?;
                let types = media_types_from_arg(args.get("media_type").and_then(Value::as_str));
                let res = self
                    .client
                    .search(&ma_url, &token, query, &types, 15)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                let mut items: Vec<Value> = Vec::new();
                for kind in ["tracks", "playlists", "albums", "artists", "radios"] {
                    let Some(arr) = res.get(kind).and_then(Value::as_array) else {
                        continue;
                    };
                    let item_kind = kind.trim_end_matches('s');
                    for raw in arr {
                        let Some(mut obj) = extract_queue_item_json(&ma_url, raw) else {
                            continue;
                        };
                        if let Some(map) = obj.as_object_mut() {
                            map.entry("kind".to_owned())
                                .or_insert_with(|| json!(item_kind));
                        }
                        items.push(obj);
                        if items.len() >= 25 {
                            break;
                        }
                    }
                    if items.len() >= 25 {
                        break;
                    }
                }
                Ok(json!({"value": {"items": items}, "state": self.music_state_json()}))
            }
            "library" => {
                let (ma_url, token, is_personal, cfg_for_lib) = self.resolve_auth()?;
                let rows = self
                    .client
                    .library_playlists(&ma_url, &token, 200)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                let merged_tokens = self.merged_profile_tokens_for(&cfg_for_lib);
                let vp_names: BTreeMap<String, String> = discover_voiceprints(&self.data_dir)
                    .into_iter()
                    .map(|vp| (vp.id, vp.name))
                    .collect();
                let mut playlists: Vec<Value> =
                    Vec::with_capacity(rows.len() + 1 + merged_tokens.len());
                if merged_tokens.is_empty() {
                    playlists.push(json!({
                        "ID": VIRTUAL_LIKED_ID,
                        "Title": "Мне нравится",
                        "Author": "Избранное",
                        "Art": "",
                        "Thumb": "",
                        "kind": "playlist",
                        "source": "music-assistant",
                    }));
                } else {
                    if cfg_for_lib.default_token.is_some() {
                        playlists.push(json!({
                            "ID": VIRTUAL_LIKED_ID,
                            "Title": "Мне нравится — Дом",
                            "Author": "Общий профиль",
                            "Art": "",
                            "Thumb": "",
                            "kind": "playlist",
                            "source": "music-assistant",
                        }));
                    }
                    for id in merged_tokens.keys() {
                        let label = vp_names.get(id).map(String::as_str).unwrap_or(id.as_str());
                        playlists.push(json!({
                            "ID": format!("{VIRTUAL_LIKED_ID}/{id}"),
                            "Title": format!("Мне нравится — {label}"),
                            "Author": "Избранное",
                            "Art": "",
                            "Thumb": "",
                            "kind": "playlist",
                            "source": "music-assistant",
                        }));
                    }
                }
                for raw in &rows {
                    let uri = raw
                        .get("uri")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| {
                            raw.get("item_id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(|id| format!("library://playlist/{id}"))
                        })
                        .unwrap_or_default();
                    let title = raw
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("")
                        .to_owned();
                    if uri.is_empty() || title.is_empty() {
                        continue;
                    }
                    let author = raw
                        .get("owner")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_default();
                    let art = extract_image_url(&ma_url, raw, raw);
                    let mut card = json!({
                        "ID": uri,
                        "Title": title,
                        "Author": author,
                        "Art": art,
                        "Thumb": art,
                        "kind": "playlist",
                        "source": "music-assistant",
                    });
                    if let Some(cnt) = raw.get("track_count").and_then(Value::as_u64) {
                        card["Count"] = json!(cnt);
                    }
                    playlists.push(card);
                }
                Ok(json!({
                    "value": {
                        "playlists": playlists,
                        "albums": [],
                        "artists": [],
                    },
                    "state": self.music_state_json()
                }))
            }
            "playlist_items" => {
                let raw_id = args
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let (ma_url, token, is_personal, rows) =
                    if let Some(target) = parse_virtual_liked_id(raw_id) {
                        let (u, t, p, _) = self.resolve_auth_for_liked(target)?;
                        let r = self
                            .client
                            .library_favorite_tracks_ordered(&u, &t, 200, "timestamp_added_desc")
                            .await
                            .map_err(|e| map_auth_error(e, p))?;
                        (u, t, p, r)
                    } else {
                        let (u, t, p, _) = self.resolve_auth()?;
                        let Some((provider, item_id)) = parse_playlist_uri(raw_id) else {
                            return Ok(json!({
                                "error": "Некорректный ID плейлиста.",
                                "state": self.music_state_json()
                            }));
                        };
                        let refresh = args.get("refresh").and_then(Value::as_bool).unwrap_or(false);
                        let r = self
                            .client
                            .playlist_tracks_by_ref(&u, &t, provider, item_id, refresh)
                            .await
                            .map_err(|e| map_auth_error(e, p))?;
                        (u, t, p, r)
                    };
                let _ = (&token, is_personal);
                let tracks: Vec<Value> = rows
                    .iter()
                    .filter_map(|raw| extract_queue_item_json(&ma_url, raw))
                    .collect();
                let total = tracks.len();
                Ok(json!({
                    "value": {"tracks": tracks, "total": total},
                    "state": self.music_state_json()
                }))
            }
            "play_liked" => self.rpc_play_liked(args, LikedTarget::Active).await,
            "play_playlist" => {
                let raw_id = args
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if let Some(target) = parse_virtual_liked_id(&raw_id) {
                    return self.rpc_play_liked(args, target).await;
                }
                let shuffle = args.get("shuffle").and_then(Value::as_bool).unwrap_or(false);
                let queue_add = args.get("queue").and_then(Value::as_bool).unwrap_or(false);
                let start_index = args.get("index").and_then(Value::as_u64).map(|i| i as usize);
                if !raw_id.is_empty() {
                    if !is_safe_ma_uri(&raw_id) {
                        return Ok(json!({
                            "error": "Некорректный URI плейлиста.",
                            "state": self.music_state_json()
                        }));
                    }
                    let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
                    let (_, queue_id) = self
                        .resolve_player(
                            &ma_url,
                            &token,
                            is_personal,
                            &cfg,
                            args.get("player_id").and_then(Value::as_str),
                        )
                        .await?;
                    let mut start_item: Option<String> = None;
                    if let Some(idx) = start_index
                        && let Some((provider, item_id)) = parse_playlist_uri(&raw_id)
                        && let Ok(rows) = self
                            .client
                            .playlist_tracks_by_ref(&ma_url, &token, provider, item_id, false)
                            .await
                        && let Some(tr) = rows.get(idx)
                        && let Some(tr_uri) = tr.get("uri").and_then(Value::as_str)
                        && is_safe_ma_uri(tr_uri)
                    {
                        start_item = Some(tr_uri.to_owned());
                    }
                    let opt = if queue_add { "add" } else { "replace" };
                    self.client
                        .play_media_opts(
                            &ma_url,
                            &token,
                            &queue_id,
                            &[raw_id],
                            opt,
                            false,
                            shuffle,
                            start_item.as_deref(),
                        )
                        .await
                        .map_err(|e| map_auth_error(e, is_personal))?;
                    if !queue_add && cfg.radio_mode_default {
                        let _ = self
                            .client
                            .set_autoplay(&ma_url, &token, &queue_id, true)
                            .await;
                    }
                    self.refresh_track_cache().await;
                    return Ok(json!({"state": self.music_state_json_with_hint(true)}));
                }
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let (clean_query, wants_shuffle) = strip_shuffle_suffix(query);
                let shuffle = shuffle || wants_shuffle;
                if is_liked_playlist_query(&clean_query) {
                    let mut liked_args = args.clone();
                    if let Some(obj) = liked_args.as_object_mut() {
                        obj.insert("shuffle".into(), json!(shuffle));
                    }
                    return self.rpc_play_liked(&liked_args, LikedTarget::Active).await;
                }
                let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
                if let Ok(lists) = self.client.library_playlists(&ma_url, &token, 200).await
                    && let Some(pl) = smart_select_playlist(&lists, &clean_query)
                {
                    let pl_uri = pl
                        .get("uri")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| is_safe_ma_uri(s))
                        .map(str::to_owned)
                        .or_else(|| {
                            pl.get("item_id")
                                .and_then(value_to_id)
                                .map(|id| format!("library://playlist/{id}"))
                        });
                    if let Some(uri) = pl_uri {
                        let (_, queue_id) = self
                            .resolve_player(
                                &ma_url,
                                &token,
                                is_personal,
                                &cfg,
                                args.get("player_id").and_then(Value::as_str),
                            )
                            .await?;
                        let opt = if queue_add { "add" } else { "replace" };
                        self.client
                            .play_media_opts(
                                &ma_url,
                                &token,
                                &queue_id,
                                &[uri],
                                opt,
                                cfg.radio_mode_default,
                                shuffle,
                                None,
                            )
                            .await
                            .map_err(|e| map_auth_error(e, is_personal))?;
                        let pl_name = pl
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or(&clean_query);
                        self.refresh_track_cache().await;
                        return Ok(json!({
                            "state": self.music_state_json_with_hint(true),
                            "value": format!("Включил плейлист «{pl_name}».")
                        }));
                    }
                }
                let mut play_args = json!({
                    "query": clean_query,
                    "media_type": "playlist"
                });
                if let Some(pid) = args.get("player_id").and_then(Value::as_str) {
                    play_args["player_id"] = json!(pid);
                }
                match self.tool_play(&play_args).await {
                    Ok(reply) => {
                        self.refresh_track_cache().await;
                        Ok(json!({"state": self.music_state_json_with_hint(true), "value": reply}))
                    }
                    Err(e) => Ok(json!({"error": e, "state": self.music_state_json()})),
                }
            }
            "enqueue" => {
                let uri = args
                    .get("id")
                    .or_else(|| args.get("query"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if !is_safe_ma_uri(&uri) {
                    return Ok(json!({
                        "error": "Некорректный URI трека.",
                        "state": self.music_state_json()
                    }));
                }
                let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
                let (_, queue_id) = self
                    .resolve_player(
                        &ma_url,
                        &token,
                        is_personal,
                        &cfg,
                        args.get("player_id").and_then(Value::as_str),
                    )
                    .await?;
                self.client
                    .play_media(&ma_url, &token, &queue_id, &[uri], "add", false)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                Ok(json!({"state": self.music_state_json()}))
            }
            "radio" => {
                let on = args.get("on").and_then(Value::as_bool).unwrap_or(true);
                let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
                let (_, queue_id) = self
                    .resolve_player(
                        &ma_url,
                        &token,
                        is_personal,
                        &cfg,
                        args.get("player_id").and_then(Value::as_str),
                    )
                    .await?;
                self.client
                    .set_autoplay(&ma_url, &token, &queue_id, on)
                    .await
                    .map_err(|e| map_auth_error(e, is_personal))?;
                let reply = if on {
                    "Включил автоподбор похожих треков."
                } else {
                    "Выключил автоподбор похожих треков."
                };
                Ok(json!({"value": reply, "state": self.music_state_json()}))
            }
            "related" => {
                let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
                let (player_id, queue_id) = self
                    .resolve_player(
                        &ma_url,
                        &token,
                        is_personal,
                        &cfg,
                        args.get("player_id").and_then(Value::as_str),
                    )
                    .await?;
                let res = match self
                    .current_track(&ma_url, &token, is_personal, &player_id)
                    .await
                {
                    Ok((uri, title, _, _)) => {
                        self.client
                            .play_media(&ma_url, &token, &queue_id, &[uri], "play", true)
                            .await
                            .map_err(|e| map_auth_error(e, is_personal))?;
                        Ok(format!("Включил похожие треки на «{title}»."))
                    }
                    Err(_) => {
                        let mut wave_args = json!({});
                        if let Some(pid) = args.get("player_id").and_then(Value::as_str) {
                            wave_args["player_id"] = json!(pid);
                        }
                        self.tool_wave(&wave_args).await
                    }
                };
                match res {
                    Ok(reply) => {
                        self.refresh_track_cache().await;
                        let st = self.music_state_json_with_hint(true);
                        Ok(json!({"state": st, "value": reply}))
                    }
                    Err(e) => Ok(json!({"error": e, "state": self.music_state_json()})),
                }
            }
            _ => Err(format!("Неизвестная операция музыки: {op}")),
        }
    }

    fn resolve_auth_for_liked(
        &self,
        target: LikedTarget<'_>,
    ) -> Result<(String, String, bool, Config), String> {
        match target {
            LikedTarget::Active => self.resolve_auth(),
            LikedTarget::Default => {
                let cfg = self.current_config();
                if !cfg.enabled {
                    return Err("Плагин Music Assistant выключен в настройках.".into());
                }
                let ma_url = normalize_ma_url(&cfg.ma_url).map_err(|e| e.message_ru())?;
                if let Some(tok) = cfg.default_token.clone() {
                    return Ok((ma_url, tok, false, cfg));
                }
                self.resolve_auth()
            }
            LikedTarget::Profile(id) => {
                let cfg = self.current_config();
                if !cfg.enabled {
                    return Err("Плагин Music Assistant выключен в настройках.".into());
                }
                let ma_url = normalize_ma_url(&cfg.ma_url).map_err(|e| e.message_ru())?;
                let merged = self.merged_profile_tokens_for(&cfg);
                let tok = merged
                    .get(id)
                    .cloned()
                    .ok_or_else(|| format!("Токен пользователя {id} не найден."))?;
                Ok((ma_url, tok, true, cfg))
            }
        }
    }

    async fn rpc_play_liked(
        &self,
        args: &Value,
        target: LikedTarget<'_>,
    ) -> Result<Value, String> {
        let shuffle = args.get("shuffle").and_then(Value::as_bool).unwrap_or(false);
        let queue_add = args.get("queue").and_then(Value::as_bool).unwrap_or(false);
        let start_index = args.get("index").and_then(Value::as_u64).map(|i| i as usize);
        let (ma_url, token, is_personal, cfg) = self.resolve_auth_for_liked(target)?;
        let (_, queue_id) = self
            .resolve_player(
                &ma_url,
                &token,
                is_personal,
                &cfg,
                args.get("player_id").and_then(Value::as_str),
            )
            .await?;
        let order_by = if start_index.is_some() {
            "timestamp_added_desc"
        } else {
            "random"
        };
        let rows = self
            .client
            .library_favorite_tracks_ordered(&ma_url, &token, 50, order_by)
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        let uris: Vec<String> = rows
            .iter()
            .filter_map(|r| r.get("uri").and_then(Value::as_str).map(str::to_owned))
            .filter(|u| is_safe_ma_uri(u))
            .take(50)
            .collect();
        if uris.is_empty() {
            return Ok(json!({
                "error": "В избранном Music Assistant пока нет треков.",
                "state": self.music_state_json()
            }));
        }
        let start_item = start_index.and_then(|idx| uris.get(idx).map(String::as_str));
        let opt = if queue_add { "add" } else { "replace" };
        self.client
            .play_media_opts(
                &ma_url,
                &token,
                &queue_id,
                &uris,
                opt,
                false,
                shuffle,
                start_item,
            )
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        self.refresh_track_cache().await;
        Ok(json!({"state": self.music_state_json_with_hint(true)}))
    }

    fn music_state_json(&self) -> Value {
        self.music_state_json_with_hint(self.sendspin.is_playing())
    }

    fn music_state_json_with_hint(&self, fallback_playing: bool) -> Value {
        let info = self
            .last_track
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (playing, paused) = match info.as_ref().map(|i| i.state.as_str()) {
            Some("playing") => (true, false),
            Some("paused") => (false, true),
            Some("idle") => (false, false),
            _ => (fallback_playing, false),
        };
        build_remote_state(playing, paused, info.as_ref())
    }

    async fn refresh_track_cache(&self) -> Option<QueueTrackInfo> {
        let (ma_url, token, is_personal, cfg) = self.resolve_auth().ok()?;
        let (player_id, _) = self
            .resolve_player(&ma_url, &token, is_personal, &cfg, None)
            .await
            .ok()?;
        let q = self
            .client
            .active_queue(&ma_url, &token, &player_id)
            .await
            .ok()?;
        let info = extract_queue_track_info(&ma_url, &q);
        *self.last_track.write().unwrap_or_else(|e| e.into_inner()) = info.clone();
        info
    }

    async fn fetch_upcoming_queue(&self, info: Option<&QueueTrackInfo>) -> Vec<Value> {
        let Some(cur) = info else {
            return Vec::new();
        };
        let Some(cur_idx) = cur.current_index else {
            return Vec::new();
        };
        if cur.queue_id.is_empty() || !is_safe_id(&cur.queue_id) {
            return Vec::new();
        }
        let Ok((ma_url, token, _, _)) = self.resolve_auth() else {
            return Vec::new();
        };
        let Ok(items) = self
            .client
            .queue_items(&ma_url, &token, &cur.queue_id, cur_idx + 1, 50)
            .await
        else {
            return Vec::new();
        };
        items
            .iter()
            .filter_map(|it| extract_queue_item_json(&ma_url, it))
            .collect()
    }

    async fn music_snapshot_json(&self) -> Value {
        let fresh = self.refresh_track_cache().await;
        let info = fresh.or_else(|| {
            self.last_track
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        });
        let (playing, paused) = match info.as_ref().map(|i| i.state.as_str()) {
            Some("playing") => (true, false),
            Some("paused") => (false, true),
            Some("idle") => (false, false),
            _ => (self.sendspin.is_playing(), false),
        };
        let upcoming = if playing || paused {
            self.fetch_upcoming_queue(info.as_ref()).await
        } else {
            Vec::new()
        };
        let liked = info.as_ref().is_some_and(|i| i.liked);
        let liked_ids: Vec<String> = match info.as_ref() {
            Some(tr) if tr.liked && !tr.id.is_empty() => vec![tr.id.clone()],
            _ => Vec::new(),
        };
        let state = build_remote_state(playing, paused, info.as_ref());
        let mut value = json!({
            "source": "music-assistant",
            "source_name": "Music Assistant",
            "active": playing || paused,
            "playing": playing,
            "paused": paused,
            "can_prev": true,
            "can_next": true,
            "can_like": true,
            "can_reorder": true,
            "liked": liked,
            "liked_ids": liked_ids,
            "queue": upcoming.len(),
            "next": upcoming,
            "pos": info.as_ref().map(|i| i.pos).unwrap_or(0.0),
            "status": if playing || paused {
                info.as_ref().map(QueueTrackInfo::status_text).unwrap_or_else(|| "Music Assistant".to_owned())
            } else {
                String::new()
            },
        });
        if let Some(ref tr) = info {
            value["track"] = tr.to_track_json();
            value["cover"] = json!(tr.art);
            if let Some(d) = tr.dur {
                value["dur"] = json!(d);
            }
        } else {
            value["cover"] = json!("");
        }
        // YaJarvis core (`music.rs`) unpacks `out["value"]` for the player UI snapshot
        // and reads `out["state"]` to update active playback state.
        json!({
            "value": value,
            "state": state,
        })
    }

    pub async fn call_tool(&self, name: &str, args: &Value) -> Result<String, String> {
        match name {
            "ma_players" => self.tool_players().await,
            "ma_search" => self.tool_search(args).await,
            "ma_play" => self.tool_play(args).await,
            "ma_control" => self.tool_control(args).await,
            "ma_playlists" => self.tool_playlists().await,
            "ma_playlist_add" => self.tool_playlist_add(args).await,
            "ma_playlist_remove" => self.tool_playlist_remove(args).await,
            "ma_like" => self.tool_like(args).await,
            "ma_dislike" => self.tool_dislike(args).await,
            "ma_wave" => self.tool_wave(args).await,
            "ma_smart_playlist" => self.tool_smart_playlist(args).await,
            _ => Err(format!("Неизвестный инструмент: {name}")),
        }
    }

    pub fn active_speaker_id(&self) -> Option<String> {
        self.active_speaker
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn active_profile_id(&self) -> Option<String> {
        self.active_profile
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn resolve_auth(&self) -> Result<(String, String, bool, Config), String> {
        let mut cfg = self.current_config();
        if !cfg.enabled {
            return Err("Плагин Music Assistant выключен в настройках.".into());
        }
        let ma_url = normalize_ma_url(&cfg.ma_url).map_err(|e| e.message_ru())?;
        cfg.profile_tokens = self.merged_profile_tokens_for(&cfg);
        let speaker = self.active_speaker_id();
        let profile = self.active_profile_id();
        let (token, is_personal) = cfg
            .token_for_identity(speaker.as_deref(), profile.as_deref())
            .ok_or_else(|| "Не задан токен Music Assistant (ma_token).".to_owned())?;
        Ok((ma_url, token, is_personal, cfg))
    }

    async fn resolve_player(
        &self,
        ma_url: &str,
        token: &str,
        is_personal: bool,
        cfg: &Config,
        requested: Option<&str>,
    ) -> Result<(String, String), String> {
        let players = self
            .client
            .players_all(ma_url, token)
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        let find_player = |pid: &str| -> Option<(String, String)> {
            find_player_by_id_or_sendspin(&players, pid)
        };
        let local_id = self.sendspin_client_id.clone();
        if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty()) {
            if req == LOCAL_SENDSPIN_ID || req.eq_ignore_ascii_case(&local_id) {
                return find_player(&local_id).ok_or_else(|| {
                    format!("Встроенный плеер колонки ({local_id}) ещё не подключён к Music Assistant.")
                });
            }
            if let Some(res) = find_player(req) {
                return Ok(res);
            }
            let low = req.to_lowercase();
            if let Some(p) = players.iter().find(|p| {
                let id = p.get("player_id").and_then(Value::as_str).unwrap_or("");
                let name = p
                    .get("display_name")
                    .or_else(|| p.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                id.eq_ignore_ascii_case(req) || name.to_lowercase().contains(&low)
            }) {
                return Ok(player_id_and_queue(p));
            }
            return Err(format!("Плеер «{req}» не найден в Music Assistant."));
        }
        let saved_state = load_state(&self.state_path());
        let wants_local = saved_state.selected_player_id == LOCAL_SENDSPIN_ID
            || saved_state.player_mode == MODE_LOCAL_SENDSPIN
            || (saved_state.selected_player_id.is_empty() && cfg.sendspin_enabled);
        if wants_local {
            let pid = if saved_state.selected_player_id.is_empty()
                || saved_state.selected_player_id == LOCAL_SENDSPIN_ID
            {
                local_id.clone()
            } else {
                saved_state.selected_player_id.clone()
            };
            return find_player(&pid).ok_or_else(|| {
                format!("Встроенный плеер колонки ({pid}) ещё не подключён к Music Assistant.")
            });
        }
        if !cfg.default_player_id.is_empty()
            && let Some(res) = find_player(&cfg.default_player_id)
        {
            return Ok(res);
        }
        if !saved_state.selected_player_id.is_empty()
            && let Some(res) = find_player(&saved_state.selected_player_id)
        {
            return Ok(res);
        }
        if players.is_empty() {
            return Err("В Music Assistant не найдено доступных плееров.".into());
        }
        if let Some(p) = players.iter().find(|p| {
            let st = p
                .get("playback_state")
                .or_else(|| p.get("state"))
                .and_then(Value::as_str)
                .unwrap_or("");
            st.eq_ignore_ascii_case("playing")
        }) {
            return Ok(player_id_and_queue(p));
        }
        let first = players
            .iter()
            .find(|p| p.get("available").and_then(Value::as_bool).unwrap_or(true))
            .unwrap_or(&players[0]);
        Ok(player_id_and_queue(first))
    }

    async fn current_track(
        &self,
        ma_url: &str,
        token: &str,
        is_personal: bool,
        player_id: &str,
    ) -> Result<(String, String, String, Option<String>), String> {
        let q = self
            .client
            .active_queue(ma_url, token, player_id)
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        let item = q
            .get("current_item")
            .and_then(|ci| ci.get("media_item"))
            .ok_or_else(|| "Сейчас ничего не играет.".to_owned())?;
        let uri = item
            .get("uri")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !is_safe_ma_uri(&uri) {
            return Err("У текущего трека нет поддерживаемого URI Music Assistant.".into());
        }
        let title = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("трек")
            .to_owned();
        let media_type = item
            .get("media_type")
            .and_then(Value::as_str)
            .unwrap_or("track")
            .to_owned();
        let lib_id = if item.get("provider").and_then(Value::as_str) == Some("library") {
            item.get("item_id").and_then(value_to_id)
        } else {
            None
        };
        Ok((uri, title, media_type, lib_id))
    }

    async fn find_playlist_id(
        &self,
        ma_url: &str,
        token: &str,
        is_personal: bool,
        query: &str,
    ) -> Result<(String, String), String> {
        let q = normalize_playlist_query(query);
        if q.is_empty() {
            return Err("Укажите название плейлиста.".into());
        }
        let lists = self
            .client
            .library_playlists(ma_url, token, 200)
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        let Some(pl) = smart_select_playlist(&lists, &q) else {
            return Err(format!("Плейлист «{query}» не найден в вашей библиотеке Music Assistant."));
        };
        let id = pl
            .get("item_id")
            .and_then(value_to_id)
            .ok_or_else(|| "У плейлиста нет ID.".to_owned())?;
        let name = pl
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(query)
            .to_owned();
        Ok((id, name))
    }

    async fn tool_players(&self) -> Result<String, String> {
        let (ma_url, token, is_personal, _) = self.resolve_auth()?;
        let players = self
            .client
            .players_all(&ma_url, &token)
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        if players.is_empty() {
            return Ok("В Music Assistant нет доступных плееров.".into());
        }
        let mut lines = Vec::new();
        for p in players.iter().take(10) {
            let name = p
                .get("display_name")
                .or_else(|| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("плеер");
            let state = p
                .get("playback_state")
                .or_else(|| p.get("state"))
                .and_then(Value::as_str)
                .unwrap_or("idle");
            let status = match state {
                "playing" => "играет",
                "paused" => "на паузе",
                _ => "остановлен",
            };
            let title = p
                .get("current_media")
                .and_then(|m| m.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if title.is_empty() {
                lines.push(format!("{name} ({status})"));
            } else {
                lines.push(format!("{name} ({status}: {title})"));
            }
        }
        Ok(format!("Плееры: {}.", lines.join("; ")))
    }

    async fn tool_search(&self, args: &Value) -> Result<String, String> {
        let (ma_url, token, is_personal, _) = self.resolve_auth()?;
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let types = media_types_from_arg(args.get("media_type").and_then(Value::as_str));
        let res = self
            .client
            .search(&ma_url, &token, query, &types, 5)
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        let found = collect_search_items(&res, &types);
        if found.is_empty() {
            return Ok(format!("Ничего не нашёл по запросу «{query}»."));
        }
        let names: Vec<String> = found
            .iter()
            .take(5)
            .map(|(_, label)| label.clone())
            .collect();
        Ok(format!("Нашёл: {}.", names.join(", ")))
    }

    async fn tool_play(&self, args: &Value) -> Result<String, String> {
        let (reply, _) = self.tool_play_structured(args).await?;
        Ok(reply)
    }

    async fn tool_play_structured(&self, args: &Value) -> Result<(String, Value), String> {
        let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
        let query = args.get("query").and_then(Value::as_str).unwrap_or("").trim();
        if query.is_empty() {
            return Err("Скажите, что включить.".into());
        }
        let (player_id, queue_id) = self
            .resolve_player(
                &ma_url,
                &token,
                is_personal,
                &cfg,
                args.get("player_id").and_then(Value::as_str),
            )
            .await?;
        let types = media_types_from_arg(args.get("media_type").and_then(Value::as_str));
        let res = self
            .client
            .search(&ma_url, &token, query, &types, 10)
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        let Some(best) = pick_best_search_item(&res, &types, query) else {
            return Ok((format!("Ничего не нашёл по запросу «{query}»."), Value::Null));
        };
        let radio_mode = args
            .get("radio_mode")
            .and_then(Value::as_bool)
            .unwrap_or(cfg.radio_mode_default);
        let opt = "replace";
        self.client
            .play_media(&ma_url, &token, &queue_id, &[best.uri.clone()], opt, false)
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        if radio_mode {
            let _ = self
                .client
                .set_autoplay(&ma_url, &token, &queue_id, true)
                .await;
        }
        let _ = player_id;
        let reply = if radio_mode {
            format!("Включил {} и похожую музыку.", best.label)
        } else {
            format!("Включил {}.", best.label)
        };
        let track_obj = json!({
            "ID": best.uri,
            "Title": best.title,
            "Author": best.author,
        });
        let value = json!({
            "ID": best.uri,
            "Title": best.title,
            "Author": best.author,
            "track": track_obj,
        });
        Ok((reply, value))
    }

    async fn tool_smart_playlist(&self, args: &Value) -> Result<String, String> {
        let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
        if !cfg.smart_playlist_enabled {
            return Err("Умный подбор музыки выключен в настройках плагина.".into());
        }
        let target_len = cfg.smart_playlist_length.clamp(1, 30);
        let Some(raw_tracks) = args.get("tracks").and_then(Value::as_array) else {
            return Err("Передайте список треков в поле tracks.".into());
        };
        let mut seen = std::collections::HashSet::<String>::new();
        let mut candidates: Vec<(String, String)> = Vec::new();
        for it in raw_tracks {
            let artist = it.get("artist").and_then(Value::as_str).unwrap_or("").trim();
            let title = it.get("title").and_then(Value::as_str).unwrap_or("").trim();
            if title.is_empty() && artist.is_empty() {
                continue;
            }
            let key = format!(
                "{}|{}",
                normalize_playlist_text(artist),
                normalize_playlist_text(title)
            );
            if !seen.insert(key) {
                continue;
            }
            candidates.push((artist.to_owned(), title.to_owned()));
            if candidates.len() >= 40 {
                break;
            }
        }
        if candidates.is_empty() {
            return Err("Список предлагаемых треков пуст.".into());
        }

        let (player_id, queue_id) = self
            .resolve_player(
                &ma_url,
                &token,
                is_personal,
                &cfg,
                args.get("player_id").and_then(Value::as_str),
            )
            .await?;
        let _ = player_id;

        let mut confirmed_uris: Vec<String> = Vec::new();
        let mut confirmed_labels: Vec<String> = Vec::new();
        let mut missing: Vec<String> = Vec::new();
        let mut seen_uris = std::collections::HashSet::<String>::new();

        for (artist, title) in candidates {
            if confirmed_uris.len() >= target_len {
                break;
            }
            let query = if artist.is_empty() {
                title.clone()
            } else if title.is_empty() {
                artist.clone()
            } else {
                format!("{artist} {title}")
            };
            let display = if artist.is_empty() {
                title.clone()
            } else if title.is_empty() {
                artist.clone()
            } else {
                format!("{artist} — {title}")
            };

            let mut matched: Option<(String, String)> = None;
            if let Ok(res) = self
                .client
                .search_with_timeout(
                    &ma_url,
                    &token,
                    &query,
                    &["track"],
                    5,
                    std::time::Duration::from_secs(4),
                )
                .await
                && let Some(arr) = res.get("tracks").and_then(Value::as_array)
            {
                matched = pick_best_track_match(arr, &artist, &title);
            }
            if matched.is_none()
                && let Ok(lib_rows) = self
                    .client
                    .library_search_tracks(&ma_url, &token, &query, 5)
                    .await
            {
                matched = pick_best_track_match(&lib_rows, &artist, &title);
            }

            if let Some((uri, label)) = matched {
                if seen_uris.insert(uri.clone()) {
                    confirmed_uris.push(uri);
                    confirmed_labels.push(label);
                }
            } else {
                missing.push(display);
            }
        }

        if confirmed_uris.is_empty() {
            let missed = missing.iter().take(10).cloned().collect::<Vec<_>>().join(", ");
            return Ok(format!(
                "В Music Assistant не нашлось ни одного из предложенных треков ({missed}). Текущая очередь не изменена — предложи другие треки."
            ));
        }

        let queue_add = args.get("queue").and_then(Value::as_bool).unwrap_or(false);
        let shuffle = args.get("shuffle").and_then(Value::as_bool).unwrap_or(false);
        let opt = if queue_add { "add" } else { "replace" };
        self.client
            .play_media_opts(
                &ma_url,
                &token,
                &queue_id,
                &confirmed_uris,
                opt,
                false,
                shuffle,
                None,
            )
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        self.refresh_track_cache().await;

        let count = confirmed_uris.len();
        let preview = confirmed_labels
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let action_text = if queue_add {
            "Добавил в очередь"
        } else {
            "Собрал и включил"
        };
        let mut reply = format!("{action_text} {count} треков: {preview}");
        if count > 5 {
            reply.push_str(&format!(" и ещё {}", count - 5));
        }
        reply.push('.');
        if !missing.is_empty() {
            let missed = missing.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
            reply.push_str(&format!(
                " Не нашёл в MA ({}): {missed}.",
                missing.len()
            ));
        }
        Ok(reply)
    }

    async fn tool_control(&self, args: &Value) -> Result<String, String> {
        let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let volume = args.get("volume").and_then(Value::as_i64);
        let (player_id, queue_id) = self
            .resolve_player(
                &ma_url,
                &token,
                is_personal,
                &cfg,
                args.get("player_id").and_then(Value::as_str),
            )
            .await?;
        if matches!(action, "prev" | "previous" | "next" | "stop") {
            self.sendspin.flush();
        }
        self.client
            .control(&ma_url, &token, &player_id, &queue_id, action, volume)
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        Ok(match action {
            "pause" => "Поставил на паузу.".into(),
            "resume" | "play" => "Продолжаю воспроизведение.".into(),
            "stop" => "Остановил музыку.".into(),
            "next" => "Переключил на следующий трек.".into(),
            "prev" | "previous" => "Вернул предыдущий трек.".into(),
            "volume_up" => "Сделал громче.".into(),
            "volume_down" => "Сделал тише.".into(),
            "volume_set" => format!("Поставил громкость {}.", volume.unwrap_or(0).clamp(0, 100)),
            _ => "Готово.".into(),
        })
    }

    async fn tool_playlists(&self) -> Result<String, String> {
        let (ma_url, token, is_personal, _) = self.resolve_auth()?;
        let lists = self
            .client
            .library_playlists(&ma_url, &token, 200)
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        let mut user_lists: Vec<&str> = Vec::new();
        let mut system_lists: Vec<&str> = Vec::new();
        for it in &lists {
            let Some(name) = it.get("name").and_then(Value::as_str) else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            if is_system_playlist_name(name) {
                system_lists.push(name);
            } else {
                user_lists.push(name);
            }
        }
        if !user_lists.is_empty() {
            let names: Vec<&str> = user_lists.into_iter().take(15).collect();
            return Ok(format!("Ваши плейлисты: {}.", names.join(", ")));
        }
        if !system_lists.is_empty() {
            let names: Vec<&str> = system_lists.into_iter().take(15).collect();
            return Ok(format!("Системные плейлисты библиотеки: {}.", names.join(", ")));
        }
        Ok("В вашей библиотеке Music Assistant пока нет плейлистов.".into())
    }

    async fn tool_playlist_add(&self, args: &Value) -> Result<String, String> {
        let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
        let playlist_query = args.get("playlist").and_then(Value::as_str).unwrap_or("");
        let (player_id, _) = self
            .resolve_player(
                &ma_url,
                &token,
                is_personal,
                &cfg,
                args.get("player_id").and_then(Value::as_str),
            )
            .await?;
        let (uri, title, _, _) = self
            .current_track(&ma_url, &token, is_personal, &player_id)
            .await?;
        let (pid, pname) = self
            .find_playlist_id(&ma_url, &token, is_personal, playlist_query)
            .await?;
        let existing = self
            .client
            .playlist_tracks(&ma_url, &token, &pid)
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        let already = existing
            .iter()
            .any(|t| t.get("uri").and_then(Value::as_str) == Some(uri.as_str()));
        if already {
            return Ok(format!("Трек «{title}» уже есть в плейлисте «{pname}»."));
        }
        self.client
            .add_playlist_tracks(&ma_url, &token, &pid, &[uri])
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        Ok(format!("Добавил «{title}» в плейлист «{pname}»."))
    }

    async fn tool_playlist_remove(&self, args: &Value) -> Result<String, String> {
        let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
        let playlist_query = args.get("playlist").and_then(Value::as_str).unwrap_or("");
        let (player_id, _) = self
            .resolve_player(
                &ma_url,
                &token,
                is_personal,
                &cfg,
                args.get("player_id").and_then(Value::as_str),
            )
            .await?;
        let (uri, title, _, _) = self
            .current_track(&ma_url, &token, is_personal, &player_id)
            .await?;
        let (pid, pname) = self
            .find_playlist_id(&ma_url, &token, is_personal, playlist_query)
            .await?;
        let existing = self
            .client
            .playlist_tracks(&ma_url, &token, &pid)
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        let positions: Vec<usize> = existing
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                let tu = t.get("uri").and_then(Value::as_str)?;
                let pos = t
                    .get("position")
                    .and_then(Value::as_u64)
                    .map(|p| p as usize)
                    .unwrap_or(i);
                (tu == uri).then_some(pos)
            })
            .collect();
        if positions.is_empty() {
            return Ok(format!("Трек «{title}» не найден в плейлисте «{pname}»."));
        }
        self.client
            .remove_playlist_tracks(&ma_url, &token, &pid, &positions)
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        Ok(format!("Убрал «{title}» из плейлиста «{pname}»."))
    }

    async fn tool_like(&self, args: &Value) -> Result<String, String> {
        let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
        let (player_id, _) = self
            .resolve_player(
                &ma_url,
                &token,
                is_personal,
                &cfg,
                args.get("player_id").and_then(Value::as_str),
            )
            .await?;
        let (uri, title, _, _) = self
            .current_track(&ma_url, &token, is_personal, &player_id)
            .await?;
        self.client
            .set_favorite(&ma_url, &token, &uri, Some(true))
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        Ok(format!("Добавил «{title}» в избранное."))
    }

    async fn tool_dislike(&self, args: &Value) -> Result<String, String> {
        let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
        let (player_id, queue_id) = self
            .resolve_player(
                &ma_url,
                &token,
                is_personal,
                &cfg,
                args.get("player_id").and_then(Value::as_str),
            )
            .await?;
        let (uri, title, _, _) = self
            .current_track(&ma_url, &token, is_personal, &player_id)
            .await?;
        self.client
            .set_favorite(&ma_url, &token, &uri, Some(false))
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        let skip = args.get("skip").and_then(Value::as_bool).unwrap_or(true);
        if skip
            && self
                .client
                .control(&ma_url, &token, &player_id, &queue_id, "next", None)
                .await
                .is_ok()
        {
            return Ok(format!("Поставил дизлайк «{title}» и переключил дальше."));
        }
        Ok(format!("Поставил дизлайк «{title}»."))
    }

    async fn tool_wave(&self, args: &Value) -> Result<String, String> {
        let (ma_url, token, is_personal, cfg) = self.resolve_auth()?;
        let (player_id, queue_id) = self
            .resolve_player(
                &ma_url,
                &token,
                is_personal,
                &cfg,
                args.get("player_id").and_then(Value::as_str),
            )
            .await?;
        let _ = player_id;
        let wave_playlist = match self.client.library_playlists(&ma_url, &token, 200).await {
            Ok(lists) => find_wave_playlist(&lists, is_personal),
            Err(MaError::UserNotPermitted) => {
                return Err(map_auth_error(MaError::UserNotPermitted, is_personal));
            }
            Err(_) => None,
        };
        if let Some((uri, name)) = wave_playlist {
            self.client
                .play_media(&ma_url, &token, &queue_id, &[uri], "play", cfg.radio_mode_default)
                .await
                .map_err(|e| map_auth_error(e, is_personal))?;
            return Ok(format!("Включил волну из плейлиста «{name}»."));
        }
        let favs = self
            .client
            .library_favorite_tracks(&ma_url, &token, cfg.wave_seed_limit)
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        let seeds: Vec<String> = if !favs.is_empty() {
            extract_uris(&favs, 5)
        } else {
            let recent = self
                .client
                .library_recent_tracks(&ma_url, &token, 20)
                .await
                .map_err(|e| map_auth_error(e, is_personal))?;
            extract_uris(&recent, 5)
        };
        if seeds.is_empty() {
            return Ok("В библиотеке Music Assistant пока нет треков для запуска волны.".into());
        }
        self.client
            .play_media(&ma_url, &token, &queue_id, &seeds, "play", true)
            .await
            .map_err(|e| map_auth_error(e, is_personal))?;
        if !favs.is_empty() {
            Ok("Включил волну по вашему избранному.".into())
        } else {
            Ok("Включил волну по последним трекам в библиотеке.".into())
        }
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else if max == 0 {
        String::new()
    } else {
        let mut out: String = s.chars().take(max - 1).collect();
        out.push('…');
        out
    }
}

fn panel_message(text: impl AsRef<str>) -> Value {
    json!({ "message": truncate_chars(text.as_ref(), MAX_PANEL_MESSAGE_CHARS) })
}

fn panel_option(value: &str, label: &str) -> Option<Value> {
    let v = value.trim();
    if v.is_empty() || v.chars().count() > MAX_PANEL_OPTION_VALUE_CHARS {
        return None;
    }
    let l = label.trim();
    let label = if l.is_empty() { v } else { l };
    Some(json!({
        "value": v,
        "label": truncate_chars(label, MAX_PANEL_LABEL_CHARS),
    }))
}

fn panel_select_prompt(step: &str, label: &str, mut options: Vec<Value>) -> Value {
    options.truncate(MAX_PANEL_OPTIONS);
    json!({
        "prompt": {
            "step": step,
            "type": "select",
            "label": truncate_chars(label, MAX_PANEL_LABEL_CHARS),
            "options": options,
        }
    })
}

fn panel_input_prompt(step: &str, kind: &str, label: &str) -> Value {
    json!({
        "prompt": {
            "step": step,
            "type": kind,
            "label": truncate_chars(label, MAX_PANEL_LABEL_CHARS),
        }
    })
}

fn panel_message_with_prompt(message: &str, mut prompt: Value) -> Value {
    if let Some(map) = prompt.as_object_mut() {
        map.insert(
            "message".into(),
            json!(truncate_chars(message, MAX_PANEL_MESSAGE_CHARS)),
        );
    }
    prompt
}

fn format_bounded_list(prefix: &str, ids: &[&str]) -> String {
    let total = ids.len();
    let mut shown = 0usize;
    for i in 0..total {
        let candidate = if i + 1 == total {
            format!("{prefix} ({total}): {}.", ids[..=i].join(", "))
        } else {
            format!("{prefix} ({total}): {}…", ids[..=i].join(", "))
        };
        if candidate.chars().count() > MAX_PANEL_MESSAGE_CHARS {
            break;
        }
        shown = i + 1;
    }
    if shown == 0 {
        return truncate_chars(&format!("{prefix} ({total})."), MAX_PANEL_MESSAGE_CHARS);
    }
    if shown == total {
        format!("{prefix} ({total}): {}.", ids[..shown].join(", "))
    } else {
        format!("{prefix} ({total}): {}…", ids[..shown].join(", "))
    }
}

fn is_system_playlist_name(name: &str) -> bool {
    let norm = name.trim().to_lowercase();
    SYSTEM_PLAYLIST_NAMES.iter().any(|s| norm == *s)
}

fn normalize_playlist_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;
    for c in raw.trim().to_lowercase().replace('ё', "е").chars() {
        if c.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            out.push(c);
            pending_space = false;
        } else {
            pending_space = true;
        }
    }
    out
}

fn normalize_playlist_query(raw: &str) -> String {
    let mut s = normalize_playlist_text(raw);
    for prefix in [
        "включи мой плейлист ",
        "включи плейлист ",
        "поставь мой плейлист ",
        "поставь плейлист ",
        "мой плейлист ",
        "плейлист ",
        "плейлисты ",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim().to_owned();
            break;
        }
    }
    s
}

fn strip_shuffle_suffix(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    let lower = trimmed.to_lowercase().replace('ё', "е");
    for suffix in [" вперемешку", " случайно", " перемешай", " шафл"] {
        if lower.ends_with(suffix) {
            let keep_len = trimmed.chars().count().saturating_sub(suffix.chars().count());
            let clean: String = trimmed.chars().take(keep_len).collect();
            return (clean.trim().to_owned(), true);
        }
    }
    (trimmed.to_owned(), false)
}

fn is_liked_playlist_query(raw: &str) -> bool {
    let q = normalize_playlist_query(raw);
    matches!(
        q.as_str(),
        "мне нравится"
            | "любимые"
            | "любимые треки"
            | "мои любимые"
            | "мои любимые треки"
            | "избранное"
            | "избранные"
            | "избранные треки"
            | "лайки"
            | "лайкнутые"
            | "понравившиеся"
    )
}

fn smart_select_playlist<'a>(lists: &'a [Value], raw_query: &str) -> Option<&'a Value> {
    let q = normalize_playlist_query(raw_query);
    if q.is_empty() {
        return None;
    }
    let q_words: Vec<&str> = q.split_whitespace().collect();
    if q_words.is_empty() {
        return None;
    }
    let mut best: Option<(i32, usize, &'a Value)> = None;
    for item in lists {
        let Some(raw_name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let name_norm = normalize_playlist_text(raw_name);
        if name_norm.is_empty() {
            continue;
        }
        let name_words: Vec<&str> = name_norm.split_whitespace().collect();
        let mut score: i32 = if name_norm == q {
            1000
        } else if name_norm.starts_with(&q) {
            700
        } else if q_words.iter().all(|w| name_words.contains(w)) {
            500
        } else if name_norm.contains(&q) {
            300
        } else {
            let matched = q_words
                .iter()
                .filter(|w| name_words.iter().any(|nw| *nw == **w || (w.len() >= 4 && nw.starts_with(**w))))
                .count();
            if matched >= 2 || (q_words.len() >= 2 && matched * 2 >= q_words.len()) {
                (matched as i32) * 100
            } else {
                0
            }
        };
        if score == 0 {
            continue;
        }
        if !is_system_playlist_name(raw_name) {
            score += 50;
        }
        let name_len = name_norm.len();
        let replace = match best {
            None => true,
            Some((best_score, best_len, _)) => {
                score > best_score || (score == best_score && name_len < best_len)
            }
        };
        if replace {
            best = Some((score, name_len, item));
        }
    }
    best.map(|(_, _, it)| it)
}

fn pick_best_track_match(items: &[Value], wanted_artist: &str, wanted_title: &str) -> Option<(String, String)> {
    let wt = normalize_playlist_text(wanted_title);
    let wa = normalize_playlist_text(wanted_artist);
    let mut best: Option<(i32, String, String)> = None;
    for item in items {
        let Some(uri) = item.get("uri").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if !is_safe_ma_uri(uri) {
            continue;
        }
        let name = item.get("name").and_then(Value::as_str).unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let artist = item
            .get("artists")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|a| a.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let nt = normalize_playlist_text(name);
        let na = normalize_playlist_text(artist);
        let mut score = 0i32;
        if !wt.is_empty() {
            if nt == wt {
                score += 100;
            } else if nt.contains(&wt) || wt.contains(&nt) {
                score += 60;
            }
        }
        if !wa.is_empty() {
            if na == wa {
                score += 50;
            } else if !na.is_empty() && (na.contains(&wa) || wa.contains(&na)) {
                score += 30;
            }
        }
        if score == 0 {
            continue;
        }
        let label = if artist.is_empty() {
            name.to_owned()
        } else {
            format!("{artist} — {name}")
        };
        let replace = match &best {
            None => true,
            Some((bs, _, _)) => score > *bs,
        };
        if replace {
            best = Some((score, uri.to_owned(), label));
        }
    }
    best.map(|(_, uri, label)| (uri, label))
}

/// Detects the shared Yandex Music virtual "My Wave" playlist (`my_wave` / `user:onyourwave`)
/// so a recognized personal user doesn't accidentally play the shared account's wave instead
/// of a dynamic `radio_playlist://` seeded from their own MA favorites.
fn is_shared_provider_wave(pl: &Value) -> bool {
    let uri = pl
        .get("uri")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if uri.starts_with("yandex_music://") {
        return true;
    }
    let provider = pl
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if provider == "yandex_music" || provider.starts_with("yandex_music--") {
        return true;
    }
    let item_id = pl
        .get("item_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if item_id == "my_wave" {
        return true;
    }
    if let Some(mappings) = pl.get("provider_mappings").and_then(Value::as_array) {
        let is_yandex_wave = mappings.iter().any(|m| {
            let dom = m
                .get("provider_domain")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let mid = m
                .get("item_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let inst = m
                .get("provider_instance")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            (dom == "yandex_music" || inst.starts_with("yandex_music")) && mid == "my_wave"
        });
        if is_yandex_wave {
            return true;
        }
    }
    false
}

fn find_wave_playlist(lists: &[Value], skip_shared_wave: bool) -> Option<(String, String)> {
    for target in WAVE_PLAYLIST_NAMES {
        for pl in lists {
            if skip_shared_wave && is_shared_provider_wave(pl) {
                continue;
            }
            let name = pl
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !name.eq_ignore_ascii_case(target) {
                continue;
            }
            if let Some(uri) = pl
                .get("uri")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|u| is_safe_ma_uri(u))
            {
                return Some((uri.to_owned(), name.to_owned()));
            }
        }
    }
    None
}

fn map_auth_error(err: MaError, is_personal: bool) -> String {
    if err == MaError::UserNotPermitted && is_personal {
        return "Ваш персональный токен Music Assistant отклонён или недостаточно прав.".into();
    }
    err.message_ru()
}

fn build_remote_state(playing: bool, paused: bool, info: Option<&QueueTrackInfo>) -> Value {
    let active = playing || paused;
    let mut obj = json!({
        "active": active,
        "playing": playing,
        "paused": paused,
        "status": if active {
            info.map(QueueTrackInfo::status_text).unwrap_or_else(|| "Music Assistant".to_owned())
        } else {
            String::new()
        },
        "pos": info.map(|i| i.pos).unwrap_or(0.0),
    });
    if let Some(tr) = info {
        obj["cur"] = tr.to_track_json();
        obj["cover"] = json!(tr.art);
        if let Some(d) = tr.dur {
            obj["dur"] = json!(d);
        }
    } else if active {
        obj["cur"] = json!({"Title": "Music Assistant", "Author": ""});
        obj["cover"] = json!("");
    } else {
        obj["cur"] = Value::Null;
        obj["cover"] = json!("");
    }
    obj
}

fn parse_playlist_uri(raw: &str) -> Option<(&str, &str)> {
    let (provider, path) = raw.trim().split_once("://")?;
    let item_id = path.strip_prefix("playlist/")?;
    if !is_safe_id(provider) || !is_safe_id(item_id) {
        return None;
    }
    Some((provider, item_id))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LikedTarget<'a> {
    Active,
    Default,
    Profile(&'a str),
}

fn parse_virtual_liked_id(raw: &str) -> Option<LikedTarget<'_>> {
    let s = raw.trim();
    if s == VIRTUAL_LIKED_ID {
        return Some(LikedTarget::Default);
    }
    let rest = s.strip_prefix(VIRTUAL_LIKED_ID)?.strip_prefix('/')?;
    if is_safe_id(rest) {
        Some(LikedTarget::Profile(rest))
    } else {
        None
    }
}

fn resolve_single_image(ma_url: &str, img: &Value) -> Option<String> {
    if let Some(path) = img.get("path").and_then(Value::as_str).map(str::trim)
        && (path.starts_with("https://") || path.starts_with("http://"))
    {
        return Some(path.to_owned());
    }
    if let Some(proxy_id) = img
        .get("proxy_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && is_safe_id(s))
        && let Ok(base) = normalize_ma_url(ma_url)
    {
        return Some(format!("{base}/imageproxy/{proxy_id}?size=512&fmt=jpg"));
    }
    None
}

fn extract_image_url(ma_url: &str, item: &Value, media_item: &Value) -> String {
    let direct = [
        item.get("image"),
        media_item.get("image"),
        media_item.get("album").and_then(|a| a.get("image")),
    ];
    for img in direct.into_iter().flatten() {
        if let Some(url) = resolve_single_image(ma_url, img) {
            return url;
        }
    }
    // `music/search` returns MediaItems with covers inside `metadata.images[]` instead of top-level `image`.
    let meta_lists = [
        media_item.get("metadata").and_then(|m| m.get("images")),
        media_item
            .get("album")
            .and_then(|a| a.get("metadata"))
            .and_then(|m| m.get("images")),
        item.get("metadata").and_then(|m| m.get("images")),
    ];
    for list in meta_lists.into_iter().flatten() {
        let Some(arr) = list.as_array() else { continue };
        // Prefer `type == "thumb"`, then fall back to any valid image entry.
        for img in arr
            .iter()
            .filter(|i| i.get("type").and_then(Value::as_str) == Some("thumb"))
            .chain(arr.iter())
        {
            if let Some(url) = resolve_single_image(ma_url, img) {
                return url;
            }
        }
    }
    String::new()
}

fn extract_queue_track_info(ma_url: &str, q: &Value) -> Option<QueueTrackInfo> {
    let item = q.get("current_item")?;
    if item.is_null() {
        return None;
    }
    let media_item = item.get("media_item").filter(|v| v.is_object()).unwrap_or(item);
    let raw_item_name = item
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let media_title = media_item
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let (title, fallback_author) = if !media_title.is_empty() {
        (media_title.to_owned(), "")
    } else if let Some((a, t)) = raw_item_name.split_once(" - ") {
        (t.trim().to_owned(), a.trim())
    } else {
        (raw_item_name.to_owned(), "")
    };
    if title.is_empty() {
        return None;
    }
    let authors: Vec<&str> = media_item
        .get("artists")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.get("name").and_then(Value::as_str).map(str::trim))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let author = if !authors.is_empty() {
        authors.join(", ")
    } else {
        fallback_author.to_owned()
    };
    let id = media_item
        .get("uri")
        .and_then(Value::as_str)
        .or_else(|| item.get("uri").and_then(Value::as_str))
        .or_else(|| item.get("queue_item_id").and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .to_owned();
    let dur = item
        .get("duration")
        .and_then(Value::as_f64)
        .or_else(|| media_item.get("duration").and_then(Value::as_f64))
        .filter(|d| d.is_finite() && *d > 0.0);
    let pos = q
        .get("elapsed_time")
        .and_then(Value::as_f64)
        .filter(|p| p.is_finite() && *p >= 0.0)
        .unwrap_or(0.0);
    let state = q
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let art = extract_image_url(ma_url, item, media_item);
    let liked = media_item.get("favorite").and_then(Value::as_bool) == Some(true);
    let queue_id = q
        .get("queue_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let current_index = q.get("current_index").and_then(Value::as_u64).map(|i| i as usize);
    Some(QueueTrackInfo {
        id,
        title,
        author,
        art,
        pos,
        dur,
        state,
        liked,
        queue_id,
        current_index,
    })
}

fn extract_queue_item_json(ma_url: &str, item: &Value) -> Option<Value> {
    if item.is_null() {
        return None;
    }
    let media_item = item.get("media_item").filter(|v| v.is_object()).unwrap_or(item);
    let raw_item_name = item.get("name").and_then(Value::as_str).unwrap_or("").trim();
    let media_title = media_item.get("name").and_then(Value::as_str).unwrap_or("").trim();
    let (title, fallback_author) = if !media_title.is_empty() {
        (media_title.to_owned(), "")
    } else if let Some((a, t)) = raw_item_name.split_once(" - ") {
        (t.trim().to_owned(), a.trim())
    } else {
        (raw_item_name.to_owned(), "")
    };
    if title.is_empty() {
        return None;
    }
    let authors: Vec<&str> = media_item
        .get("artists")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.get("name").and_then(Value::as_str).map(str::trim))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let author = if !authors.is_empty() {
        authors.join(", ")
    } else {
        fallback_author.to_owned()
    };
    let id = media_item
        .get("uri")
        .and_then(Value::as_str)
        .or_else(|| item.get("uri").and_then(Value::as_str))
        .or_else(|| item.get("queue_item_id").and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .to_owned();
    let dur = item
        .get("duration")
        .and_then(Value::as_f64)
        .or_else(|| media_item.get("duration").and_then(Value::as_f64))
        .filter(|d| d.is_finite() && *d > 0.0);
    let art = extract_image_url(ma_url, item, media_item);
    let mut obj = json!({
        "ID": id,
        "Title": title,
        "Author": author,
        "source": "music-assistant",
    });
    if !art.is_empty() {
        obj["Art"] = json!(art);
        obj["Thumb"] = json!(art);
    }
    if let Some(d) = dur {
        obj["Dur"] = json!(d);
        obj["Duration"] = json!(d);
    }
    Some(obj)
}

fn is_generic_music_query(raw: &str) -> bool {
    let mut norm = String::with_capacity(raw.len());
    let mut pending_space = false;
    for c in raw.trim().to_lowercase().replace('ё', "е").chars() {
        if c.is_whitespace() {
            pending_space = true;
        } else if !".,!?…;:-—\"'«»()".contains(c) {
            if pending_space && !norm.is_empty() {
                norm.push(' ');
            }
            pending_space = false;
            norm.push(c);
        }
    }
    matches!(
        norm.as_str(),
        "музыка"
            | "музыку"
            | "включи музыку"
            | "поставь музыку"
            | "давай музыку"
            | "music"
            | "play music"
            | "play some music"
            | "песня"
            | "песню"
            | "песни"
            | "чтонибудь"
            | "что нибудь"
    )
}

/// Resolves a player by direct `player_id`, MA 2.11+ `legacy_ids`, Sendspin
/// `device_info.identifiers.uuid`, `protocols[].protocol_id`, or Sendspin name.
fn find_player_by_id_or_sendspin(players: &[Value], pid: &str) -> Option<(String, String)> {
    let target = pid.trim();
    if target.is_empty() {
        return None;
    }
    if let Some(p) = players
        .iter()
        .find(|p| p.get("player_id").and_then(Value::as_str) == Some(target))
    {
        return Some(player_id_and_queue(p));
    }
    if let Some(p) = players.iter().find(|p| {
        p.get("player_id")
            .and_then(Value::as_str)
            .is_some_and(|id| id.eq_ignore_ascii_case(target))
    }) {
        return Some(player_id_and_queue(p));
    }
    if let Some(p) = players.iter().find(|p| {
        p.get("legacy_ids")
            .and_then(Value::as_array)
            .is_some_and(|ids| {
                ids.iter().any(|v| {
                    v.as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case(target))
                })
            })
    }) {
        return Some(player_id_and_queue(p));
    }
    if let Some(p) = players.iter().find(|p| {
        p.get("device_info")
            .and_then(|d| d.get("identifiers"))
            .and_then(|id| id.get("uuid"))
            .and_then(Value::as_str)
            .is_some_and(|u| u.eq_ignore_ascii_case(target))
    }) {
        return Some(player_id_and_queue(p));
    }
    if let Some(p) = players.iter().find(|p| {
        p.get("protocols")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|proto| {
                    proto
                        .get("protocol_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| id.eq_ignore_ascii_case(target))
                })
            })
    }) {
        return Some(player_id_and_queue(p));
    }
    let low = target.to_lowercase();
    if let Some(p) = players.iter().find(|p| {
        let is_sendspin = p
            .get("provider")
            .and_then(Value::as_str)
            .is_some_and(|prov| prov.eq_ignore_ascii_case("sendspin"));
        let name = p
            .get("display_name")
            .or_else(|| p.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        is_sendspin && name.to_lowercase().contains(&low)
    }) {
        return Some(player_id_and_queue(p));
    }
    None
}

fn player_id_and_queue(player: &Value) -> (String, String) {
    let pid = player
        .get("player_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let qid = player
        .get("active_source")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&pid)
        .to_owned();
    (pid, qid)
}

fn value_to_id(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        let t = s.trim();
        return (!t.is_empty()).then(|| t.to_owned());
    }
    v.as_i64()
        .map(|n| n.to_string())
        .or_else(|| v.as_u64().map(|n| n.to_string()))
}

fn media_types_from_arg(raw: Option<&str>) -> Vec<&'static str> {
    match raw.unwrap_or("").trim() {
        "track" => vec!["track"],
        "artist" => vec!["artist"],
        "album" => vec!["album"],
        "playlist" => vec!["playlist"],
        "radio" => vec!["radio"],
        _ => vec!["track", "artist", "album", "playlist", "radio"],
    }
}

#[derive(Debug, Clone)]
struct SearchCandidate {
    uri: String,
    title: String,
    author: String,
    label: String,
}

fn translit_ru_to_lat(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let mapped = match c {
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'е' | 'ё' => "e",
            'ж' => "zh",
            'з' => "z",
            'и' | 'й' => "i",
            'к' => "k",
            'л' => "l",
            'м' => "m",
            'н' => "n",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' => "u",
            'ф' => "f",
            'х' => "h",
            'ц' => "ts",
            'ч' => "ch",
            'ш' => "sh",
            'щ' => "sch",
            'ъ' | 'ь' => "",
            'ы' => "y",
            'э' => "e",
            'ю' => "yu",
            'я' => "ya",
            other => {
                out.push(other);
                continue;
            }
        };
        out.push_str(mapped);
    }
    out
}

fn word_matches_fuzzy(q_word: &str, c_word: &str) -> bool {
    if q_word == c_word {
        return true;
    }
    let qt = translit_ru_to_lat(q_word);
    let ct = translit_ru_to_lat(c_word);
    if qt == ct {
        return true;
    }
    let q_chars = qt.chars().count();
    let c_chars = ct.chars().count();
    if q_chars >= 4 && c_chars >= 4 {
        let prefix: String = qt.chars().take(4).collect();
        if ct.starts_with(&prefix) {
            return true;
        }
        let c_prefix: String = ct.chars().take(4).collect();
        if qt.starts_with(&c_prefix) {
            return true;
        }
    }
    false
}

fn pick_best_search_item(res: &Value, types: &[&str], query: &str) -> Option<SearchCandidate> {
    let q_norm = normalize_playlist_text(query);
    let q_trans = translit_ru_to_lat(&q_norm);
    let q_words: Vec<&str> = q_norm
        .split_whitespace()
        .filter(|w| w.chars().count() >= 2)
        .collect();

    let mut best: Option<(i32, usize, SearchCandidate)> = None;
    let mut order_idx: usize = 0;

    for t in types {
        let key = match *t {
            "track" => "tracks",
            "artist" => "artists",
            "album" => "albums",
            "playlist" => "playlists",
            "radio" => "radio",
            _ => continue,
        };
        let kind_bonus: i32 = match *t {
            "track" => 10,
            "artist" => 8,
            "album" => 6,
            "playlist" => 4,
            "radio" => 2,
            _ => 0,
        };
        let Some(arr) = res.get(key).and_then(Value::as_array) else {
            continue;
        };
        for item in arr {
            let uri = item.get("uri").and_then(Value::as_str).unwrap_or("");
            if !is_safe_ma_uri(uri) {
                continue;
            }
            let title = item.get("name").and_then(Value::as_str).unwrap_or("").trim();
            if title.is_empty() {
                continue;
            }
            let author = item
                .get("artists")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|x| x.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let t_norm = normalize_playlist_text(title);
            let a_norm = normalize_playlist_text(author);
            let t_trans = translit_ru_to_lat(&t_norm);
            let a_trans = translit_ru_to_lat(&a_norm);
            let t_words: Vec<&str> = t_norm.split_whitespace().collect();
            let a_words: Vec<&str> = a_norm.split_whitespace().collect();

            let mut score: i32 = kind_bonus;
            if !q_norm.is_empty() {
                if t_norm == q_norm || t_trans == q_trans {
                    score += if *t == "artist" && q_words.len() <= 2 {
                        1100
                    } else {
                        1000
                    };
                } else if t_norm.contains(&q_norm) || t_trans.contains(&q_trans) {
                    score += 200;
                }
            }
            if !q_words.is_empty() {
                let mut matched_title = 0i32;
                let mut matched_author = 0i32;
                let mut all_in_title = true;
                let mut all_in_combined = true;
                for qw in &q_words {
                    let in_t = t_words.iter().any(|tw| word_matches_fuzzy(qw, tw));
                    let in_a = a_words.iter().any(|aw| word_matches_fuzzy(qw, aw));
                    if in_t {
                        matched_title += 1;
                    } else {
                        all_in_title = false;
                    }
                    if in_a {
                        matched_author += 1;
                    }
                    if !in_t && !in_a {
                        all_in_combined = false;
                    }
                }
                score += matched_title * 120 + matched_author * 90;
                if all_in_title {
                    score += 600;
                } else if all_in_combined {
                    score += 500;
                }
            }
            if *t == "artist" && !q_norm.is_empty() && word_matches_fuzzy(&q_norm, &t_norm) {
                score += 750;
            }
            if *t == "playlist" && !a_norm.is_empty() && !q_words.is_empty() {
                if q_words.iter().any(|qw| word_matches_fuzzy(qw, &a_trans)) {
                    score += 150;
                }
            }

            let label = if author.is_empty() {
                title.to_owned()
            } else {
                format!("{author} — {title}")
            };
            let cand = SearchCandidate {
                uri: uri.to_owned(),
                title: title.to_owned(),
                author: author.to_owned(),
                label,
            };
            let replace = match &best {
                None => true,
                Some((bs, bidx, _)) => score > *bs || (score == *bs && order_idx < *bidx),
            };
            if replace {
                best = Some((score, order_idx, cand));
            }
            order_idx += 1;
        }
    }
    best.map(|(_, _, c)| c)
}

fn collect_search_items(res: &Value, types: &[&str]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for t in types {
        let key = match *t {
            "track" => "tracks",
            "artist" => "artists",
            "album" => "albums",
            "playlist" => "playlists",
            "radio" => "radio",
            _ => continue,
        };
        if let Some(arr) = res.get(key).and_then(Value::as_array) {
            for item in arr {
                let uri = item.get("uri").and_then(Value::as_str).unwrap_or("");
                if !is_safe_ma_uri(uri) {
                    continue;
                }
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                let artist = item
                    .get("artists")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(|x| x.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let label = if artist.is_empty() {
                    name.to_owned()
                } else {
                    format!("{artist} — {name}")
                };
                out.push((uri.to_owned(), label));
            }
        }
    }
    out
}

fn extract_uris(items: &[Value], max: usize) -> Vec<String> {
    items
        .iter()
        .filter_map(|it| it.get("uri").and_then(Value::as_str))
        .filter(|u| is_safe_ma_uri(u))
        .take(max)
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests;
