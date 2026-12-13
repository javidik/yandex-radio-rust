# yam-radio — Яндекс Радио на Rust для Windows

Консольный плеер «Моей волны» и радиостанций Яндекс Музыки на чистом Rust
(без Electron и без внешнего mpv — звук через rodio/symphonia).

Сборка — **GitHub Actions** (`.github/workflows/build-windows.yml`, `windows-latest`):
артефакты `yam-radio-win-x64` (x86_64) и `yam-radio-win-i686` (32-bit) в каждом запуске.

## Референс и механизм радио

Найденная сборка — [SpolzerMod/yamusic-rs](https://github.com/SpolzerMod/yamusic-rs)
(v1.2.1, `yamusic-rs.exe` в релизах): неофициальный клиент Яндекс Музыки на Rust/Slint под
Windows/macOS/Linux. Работает **только по входу в аккаунт** (гостевого режима нет).
Этот проект повторяет тот же механизм получения радио (свой код, без копирования
GPL-ядра upstream):

1. **Вход по коду устройства** — `POST https://oauth.yandex.ru/device/code`
   (`scope=music:content music:read music:write`, постоянный `device_id`), код на
   `https://ya.ru/device`; опрос `POST /token` (`grant_type=device_code`), дальше
   `refresh_token`. Токен лежит в `%APPDATA%\yam-radio\token.json`.
2. **Заголовки десктопного клиента** — `X-Yandex-Music-Client: YandexMusicDesktopAppWindows/…`,
   `X-Yandex-Music-Device: manufacturer=; model=; uuid=…; os=win32; …`,
   `X-Yandex-Music-Without-Invocation-Info: 1`, `Authorization: OAuth …`.
3. **Rotor-сессия волны** — `POST /rotor/session/new`
   `{seeds, includeTracksInResponse:true, includeWaveModel:true, interactive:true}`
   → `radioSessionId`, `batchId`, пачка треков. Для «Моей волны» (`user:onyourwave`)
   добавляются настройки из `GET /rotor/wave/last`. Следующие пачки —
   `POST /rotor/session/{id}/tracks` c `queue` из уже сыгранных треков.
4. **Фидбек** — `POST /rotor/session/{id}/feedback/`:
   `radioStarted` / `trackStarted` / `trackFinished` / `skip`
   (`trackId` в формате `id:albumId`, ISO-8601 `timestamp`, `from` вида
   `desktop-radio-genre-rock-default`). По фидбеку волна подстраивается.
5. **Прямая MP3-ссылка** — `GET /tracks/{id:albumId}/download-info` → XML
   (`host`, `path`, `ts`, `s`) → подпись `md5(соль + path[1:] + s)` →
   `https://{host}/get-mp3/{sign}/{ts}{path}`. Соль и OAuth-креды — публичные
   константы официального Android-приложения (те же в открытых библиотеках).

- Установщики (Inno Setup): артефакты `yam-radio-setup-i686` и `yam-radio-setup-x64` — установка в `%LOCALAPPDATA%\Programs\YamRadio`, ярлык в меню «Пуск», удаляется обычным способом.

## Использование

```bat
yam-radio.exe                      :: «Моя волна», первый запуск — вход по коду
yam-radio.exe --station genre:jazz :: другая станция
yam-radio.exe --list-stations      :: список станций
yam-radio.exe --check              :: проверка без звука: вход → сессия → стрим
yam-radio.exe --url-only           :: печатать MP3-ссылки вместо звука
yam-radio.exe --token <oauth>      :: готовый токен вместо входа по коду
```

Управление: `Enter` — следующий трек, `l` — «нравится», `d` — «не нравится», `q` — выход.

## Ограничения

- Полные треки — только с подпиской Яндекс Музыки/Плюс; без неё API отдаёт 30-секундные превью.
- 32-битная версия (`yam-radio-win-i686`) — для 32-битной Windows; на 64-битной работает любая.
- Неофициальный API, проект не аффилирован с Яндексом; API может измениться в любой момент.

## Сборка локально (необязательно)

```bash
cargo test --release
cargo build --release --target i686-pc-windows-msvc
```
