# Music Assistant для YaJarvis

**Версия: 0.3.13** · `api: 2` · `min_core: 0.11.9` · `category: "media"` · `types: ["music"]`

Плагин для подключения колонок **YaJarvis** к **Music Assistant 2.11+** с поддержкой разных пользователей на основании распознавания голоса: колонка узнаёт, кто говорит, и автоматически переключается на его аккаунт — со своими лайками, дизлайками, плейлистами и персональной волной. Включает управление очередью («Дальше», переключение, удаление), «Похожие», быстрые команды и прямой вывод звука на саму колонку через **Sendspin WebSocket → `music.pcm` → `aplay`**.

[![release](https://img.shields.io/github/v/release/xpoh697/yajarvis-plugin-music-assistant?color=23232e&labelColor=14141b&style=flat-square)](https://github.com/xpoh697/yajarvis-plugin-music-assistant/releases/latest)
[![build](https://img.shields.io/github/actions/workflow/status/xpoh697/yajarvis-plugin-music-assistant/release.yml?label=build&color=23232e&labelColor=14141b&style=flat-square)](https://github.com/xpoh697/yajarvis-plugin-music-assistant/actions)
[![license](https://img.shields.io/badge/license-MIT-23232e?color=23232e&labelColor=14141b&style=flat-square)](LICENSE)

| Поле манифеста | Значение |
| --- | --- |
| `id` | `music-assistant` |
| `kind` | `rust` (`api: 2`) |
| `min_core` | `0.11.9` |
| `category` | `media` |
| `types` | `["music"]` |
| `provides` | `tools`, `commands`, `events`, `music` |
| `permissions` | `tools`, `commands`, `events`, `music.pcm` |

## Архитектура

- **Один общий аккаунт Spotify / Яндекс Музыки** подключается в Music Assistant 2.11+.
- **Раздельные пользователи в MA** (например, `Пользователь 1`, `Пользователь 2`, `Дом`) создаются с персональными Long-Lived Access Token (LLAT).
- **Прямое воспроизведение** работает по WebSocket (`Sendspin player@v1`, PCM16 LE 48000 Гц стерео) без зависимости от mDNS и проксирования через Home Assistant.

## Установка

1. Возьмите архив под архитектуру колонки из релизов или соберите самостоятельно:
   - `dist/jarvis-plugin-arm64.zip` (Linux aarch64)
   - `dist/jarvis-plugin-armv7.zip` (Linux armv7)
   - `dist/jarvis-plugin-android-arm64.zip` (Android ARM64 / Станция 1)
2. В сборках YaJarvis с поддержкой загрузки `.zip` (PR #352) плагин ставится и обновляется прямо через карточку плагина в веб-панели.
3. Заполните `ma_url` и общий `ma_token` в настройках плагина.

## Что нового

История изменений вынесена в отдельный файл: [CHANGELOG.md](CHANGELOG.md).

## Настройки в панели YaJarvis

| Настройка | Тип | Обяз. | По умолчанию | Описание |
| --- | --- | --- | --- | --- |
| `enabled` | `bool` | — | `true` | Включить плагин |
| `ma_url` | `text` | да | `""` | Адрес Music Assistant (например, `http://192.0.2.10:8095` или `https://ma.example.org`) |
| `ma_token` | `password` | да | `""` | Общий LLAT Music Assistant (профиль «Дом» / fallback) |
| `sendspin_enabled` | `bool` | — | `true` | Воспроизводить звук на этой колонке через Sendspin |
| `sendspin_url` | `text` | — | `""` | Необязательный адрес Sendspin WebSocket (`ws://` / `wss://`); если пусто — вычисляется автоматически как `ws(s)://<хост ma_url>/sendspin` |
| `wave_seed_limit` | `number` | — | `50` (`5..100`) | Сколько избранных треков брать для запуска волны |
| `radio_mode_default` | `bool` | — | `false` | Бесконечная очередь (radio mode): автоматически догружать похожие треки после окончания плейлиста или трека |
| `smart_playlist_enabled` | `bool` | — | `false` | Умный подбор музыки (LLM): включает инструмент `ma_smart_playlist` для сборки плейлиста по описанию настроения/темы |
| `smart_playlist_length` | `number` | — | `15` (`1..30`) | Длина умного плейлиста (треков) |

> Для обратной совместимости старые поля `default_player_id` и `profile_tokens` из прежних `plugins.json` продолжают читаться молча, но из формы настроек `plugin.json` удалены.

### Кнопки в карточке плагина (`actions`)

- `select-player` — выбрать плеер по умолчанию (список плееров MA или «Эта колонка (Sendspin)»); сохраняется в `data_dir/state.json`.
- `bind-user` — пошаговая привязка пользователя биометрии к персональному LLAT Music Assistant (`data_dir/profile_tokens.json`, права `0600`).
- `list-bindings` — показать привязанных пользователей (без токенов).
- `unbind-user` — удалить привязку пользователя из `data_dir/profile_tokens.json`.

## Умный подбор музыки (LLM)

По умолчанию выключено. Чтобы включить:

1. В карточке плагина включите **«Умный подбор музыки (LLM)»** (`smart_playlist_enabled`).
2. Задайте **«Длина умного плейлиста (треков)»** (`smart_playlist_length`, от `1` до `30`, по умолчанию `15`).
3. Сохраните настройки (после изменения манифеста/обновления плагина инструмент `ma_smart_playlist` станет доступен LLM).

### Как это работает

- **Когда опция включена:**
  - По описанию настроения, жанра или ситуации LLM предлагает конкретный список треков (`artist` + `title`) нужной длины и передаёт его в `ma_smart_playlist`.
  - Плагин проверяет каждый трек в Music Assistant через `music/search` (таймаут `4 с` на трек); если поиск пуст или затянулся — дополнительно ищет в локальной медиатеке (`music/tracks/library_items`).
  - Подтверждённые треки дедуплицируются и запускаются в текущей очереди (поддерживаются добавление в конец очереди и `shuffle`).
  - Если часть треков не нашлась, плагин сообщает об этом LLM, чтобы она могла предложить замены.
  - Если MA не подтвердил **ни одного** трека, текущая очередь остаётся нетронутой.
- **Когда опция выключена:** инструмент `ma_smart_playlist` скрыт от LLM, а обычные голосовые запросы работают через поиск `ma_play` / `ma_wave` (и при необходимости `radio_mode_default`).

### Примеры запросов

| Фраза после обращения к ассистенту | Что произойдёт |
| --- | --- |
| «Подбери и включи плейлист с лёгкой электронной музыкой для душевных разговоров» | LLM предложит подборку → плагин проверит треки в MA и запустит очередь |
| «Собери бодрый плейлист для тренировки в зале» | Аналогично: проверка доступности в MA и запуск подтверждённых треков |
| «Добавь в очередь 5 спокойных джазовых композиций на вечер» | Проверенные треки добавятся в конец текущей очереди (`queue: true`) |
| «Включи плейлист Дорога вперемешку» | Умный поиск готового плейлиста в библиотеке MA с `shuffle: true` (работает в обоих режимах) |
| «Включи мне нравится» / «Включи мои любимые треки» | Запуск избранных треков активного пользователя |

## Разделение пользователей по голосу (биометрия)

Привязка токенов MA выполняется к **пользователям биометрии** из `voiceprints.json` (читаются только `id` и `name`, эмбеддинги голоса сразу отбрасываются), а **не** к ассистентам-персонам.

- В **YaJarvis `0.11.9+`** ядро уже штатно отправляет событие `dialog.speaker` с полем `speaker: SpeakerMatch | null`, поэтому переключение LLAT по голосу работает из коробки.
- При `confident: false`, `speaker: null` или `dialog.ended` активный говорящий сбрасывается на общий `ma_token`.
- При `401`/`403` от персонального токена **тихого отката на общий токен нет** — возвращается явная ошибка.

## Sendspin: разные подсети и обратный прокси

Sendspin **не требует mDNS**. Если колонка и Music Assistant находятся в разных подсетях:

1. Укажите внешний HTTPS-адрес Music Assistant в `ma_url` (например, `https://ma.example.org`).
2. В обратном прокси (например, Nginx Proxy Manager) проксируйте `/sendspin` на порт `8927` сервера MA с включённым **Websockets Support** (`wss://<domain>/sendspin`).
3. При необходимости задайте другой адрес явно в `sendspin_url`.

### Маппинг `client_id` в MA 2.11+

Плагин сохраняет стабильный `sendspin_client_id` (`yajarvis-<8 hex>`) в `data_dir/state.json`. Music Assistant 2.11+ назначает плееру свой внутренний `player_id` (например, `pl0123456789ab`), а Sendspin `client_id` хранит в `device_info.identifiers.uuid`, `protocols[].protocol_id` и имени плеера.

Плагин автоматически сопоставляет `sendspin_client_id` с реальным `player_id`/`queue_id` (проверяя `player_id`, `legacy_ids`, `device_info.identifiers.uuid`, `protocols[].protocol_id` и имя среди провайдера `sendspin`). Если локальный плеер ещё не подключён к MA, возвращается явная ошибка (без случайного запуска музыки на другом плеере).

## Интеграция с виджетом «Плеер» (`music` RPC)

- `snapshot` возвращает `{"value": {...}, "state": {...}}` с полями трека (`ID`, `Title`, `Author`, `Art`, `Thumb`, `Dur`), обложкой `cover`, позицией `pos`, длительностью `dur`, состоянием избранного (`can_like: true`, `liked`, `liked_ids`), признаком `can_reorder: true` и предстоящей очередью из MA (`queue`, `next` из `player_queues/items`).
- Поддерживаются операции плеера `radio` (`player_queues/autoplay`), `related` (`radio_playlist://playlist/<текущий_трек>`), `queue_play` (`player_queues/play_index`), `queue_move` (`player_queues/move_item`, drag-and-drop в «Дальше»), `unqueue` (`player_queues/delete_item`), `seek` (`player_queues/seek`), `play_id`, `like` (`music/favorites/set_item`: `true` / `null`) и `dislike` (`false` + `next`).
- Перед отправкой в `music.pcm` применяется коэффициент громкости/приглушения, чтобы `jarvis-vqe` получал точный опорный сигнал AEC.
- Для обложки предпочитается публичный URL (`image.path`), иначе формируется прокси-адрес `{ma_url}/imageproxy/{proxy_id}?size=512&fmt=jpg`.
- `music.state` передаёт валидный объект `Remote` (`active`, `playing`, `paused`, `cur`, `cover`, `pos`, `dur`, `status`).
- Общие голосовые запросы (`play_music` с `"музыка"`, `"включи музыку"`, `"что-нибудь"`, `"play some music"` и т. п., но **не** пустая строка) автоматически запускают `ma_wave` (`My Wave` / `Infinite Mix (favorites)` или радио по избранному / последним трекам).
- Таймауты HTTP API: **10 с** для обычных команд, **30 с** для `player_queues/play_media` и `music/search`.
- При не-2xx ответах MA плагин читает строковое поле `details`/`error` (с маскированием токена).

## Инструменты LLM

- `ma_players` — список плееров и текущего трека.
- `ma_search` — поиск треков, артистов, альбомов, плейлистов и радио.
- `ma_play` — поиск и запуск (`radio_mode: true` разворачивается в нативный `radio_playlist://playlist/<seed-uri>` для MA 2.11+).
- `ma_control` — `pause`, `resume`, `stop`, `next`, `prev`, `volume_up`, `volume_down`, `volume_set`.
- `ma_playlists`, `ma_playlist_add`, `ma_playlist_remove` — раздельные плейлисты в библиотеке MA текущего пользователя (пользовательские выводятся раньше системных).
- `ma_like`, `ma_dislike` — избранное и дизлайки MA текущего пользователя (`music/favorites/set_item` с `favorite: true`/`false`; при дизлайке по умолчанию переключает на следующий трек; снятие лайка доступно через сердечко в виджете «Плеер»).
- `ma_wave` — аналог «Моей волны» (личный плейлист `My Wave` / `Infinite Mix (favorites)` либо `radio_playlist://playlist/<seed-uri>` по избранному / последним трекам; для персональных токенов общий виртуальный плейлист `My Wave` Яндекс Музыки пропускается).
- `ma_smart_playlist` — *(появляется только при `smart_playlist_enabled: true`)* сборка и запуск плейлиста по списку `{ artist, title }`, предложенному LLM, с проверкой через `music/search` и fallback в локальную медиатеку.

## Быстрые команды (`commands`)

- `ма волна` / `включи волну в music assistant` / `моя волна в ма`
- `ма пауза`
- `ма продолжи` / `ма играй`
- `ма стоп`
- `ма дальше` / `ма следующий`
- `ма назад` / `ма предыдущий`
- `ма лайк`
- `ма дизлайк` / `ма не нравится` / `дизлайк в ма` / `дизлайк` / `поставь дизлайк` / `не нравится` / `мне не нравится`

## Безопасность

- `state.json` и `profile_tokens.json` записываются атомарно с правами `0600`.
- Токены не попадают в логи и сообщения об ошибках (заменяются на `[redacted]`).
- Валидируются `ma_url`, `sendspin_url`, медиа-URI, ID плейлистов/плееров и ALSA-устройство для `aplay -D`; запуск `aplay` выполняется без shell.

## Тесты и сборка

```sh
cargo test --locked --workspace
sh build.sh
```

`build.sh` по умолчанию собирает все три архитектуры (требуются Rust, `zig` для Linux-таргетов, `ANDROID_NDK_HOME` r25+ для `android-arm64` и `zip`):
- `dist/jarvis-plugin-arm64.zip`
- `dist/jarvis-plugin-armv7.zip`
- `dist/jarvis-plugin-android-arm64.zip`
- `dist/SHA256SUMS`

Для выборочной сборки без NDK или без `zig`:

```sh
PLUGIN_ARCHES="arm64 armv7" sh build.sh
PLUGIN_ARCHES=android-arm64 ANDROID_NDK_HOME=/path/to/ndk sh build.sh
```

## Известные ограничения

- **ALSA `dmix` при жёсткой остановке:** если завершить процесс плагина сигналом `SIGTERM`/`SIGKILL` во время воспроизведения, дочерний `aplay` может не успеть закрыть `dmix`. Перед обновлением останавливайте воспроизведение (или при зависании снимите осиротевший `aplay`, освободив `/dev/snd/pcmC0D0p`).
- **Обратная совместимость:** `default_player_id` и `profile_tokens` скрыты из формы настроек, но читаются из старых `plugins.json`.

## Лицензия

MIT — см. [LICENSE](LICENSE).
