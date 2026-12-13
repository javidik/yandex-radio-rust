//! yam-radio — «Моя волна» / радио Яндекс Музыки на Rust для Windows.
//!
//! Работает только по входу в аккаунт: вход по коду устройства
//! (ya.ru/device), без анонимного режима. Радио — через rotor-сессии
//! (`/rotor/session/new|tracks|feedback`), как в референсном
//! Rust-клиенте SpolzerMod/yamusic-rs. Прямая MP3-ссылка собирается
//! из download-info с md5-подписью, звук — rodio/symphonia.

use md5::{Digest as Md5Digest, Md5};
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as Sha256Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::io::{self, BufRead, Cursor};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const API_BASE: &str = "https://api.music.yandex.net";
const OAUTH_BASE: &str = "https://oauth.yandex.ru";
// Публичные креды официального Android-приложения Яндекс Музыки
// (те же, что в открытых библиотеках yandex-music-api / yamusic-rs).
const OAUTH_CLIENT_ID: &str = "23cabbbdc6cd418abb4b39c32c41195d";
const OAUTH_CLIENT_SECRET: &str = "53bc75238f0c4d08a118e51fe9203300";
const SCOPE: &str = "music:content music:read music:write";
const MP3_SALT: &str = "XGRlBW9FXlekgbPrRHuSiA";
const ANDROID_CLIENT: &str = "YandexMusicAndroid/24023621";
const DESKTOP_CLIENT: &str = "YandexMusicDesktopAppWindows/5.126.1";
const WAVE_SEED: &str = "user:onyourwave";
const WAVE_FROM: &str = "desktop-wave_landing_screen-my_wave-radio-default";
const DEDUP_WINDOW: usize = 100;

type Res<T> = Result<T, String>;

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn md5_hex(data: &[u8]) -> String {
    Md5::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Календарная дата из числа дней после 1970-01-01 (алгоритм civil_from_days).
fn civil_from_days(z_in: i64) -> (i64, u32, u32) {
    let z = z_in + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// ISO 8601 в UTC с миллисекундами, как `new Date().toISOString()`.
fn iso_now() -> String {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, day) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_millis()
    )
}

fn config_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.is_empty() {
            return PathBuf::from(appdata).join("yam-radio");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".config").join("yam-radio");
        }
    }
    PathBuf::from(".yam-radio")
}

/// Постоянный id устройства (32 hex): Яндекс показывает его в списке устройств аккаунта.
fn device_id() -> String {
    let path = config_dir().join("device");
    if let Ok(id) = std::fs::read_to_string(&path) {
        let id = id.trim().to_string();
        if id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit()) {
            return id;
        }
    }
    let seed = format!(
        "{:?}{}{}",
        SystemTime::now(),
        std::process::id(),
        config_dir().display()
    );
    let id = md5_hex(seed.as_bytes());
    let _ = std::fs::create_dir_all(config_dir());
    let _ = std::fs::write(&path, &id);
    id
}

/// Заголовок `X-Yandex-Music-Device` в формате десктопного клиента.
fn device_header() -> String {
    let id = device_id();
    let uuid = format!(
        "{}-{}-{}-{}-{}",
        &id[..8],
        &id[8..12],
        &id[12..16],
        &id[16..20],
        &id[20..32]
    );
    let device = sha256_hex(id.as_bytes());
    format!("manufacturer=; model=; uuid={uuid}; os=win32; os_version=; device_id={device}; clid=0")
}

/// Токен уходит только по https и только на хосты Яндекса.
fn token_allowed(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    if u.scheme() != "https" {
        return false;
    }
    let Some(host) = u.host_str() else {
        return false;
    };
    ["yandex.net", "yandex.ru"]
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

// ---------- вход в аккаунт (device flow) ----------

#[derive(Serialize, Deserialize)]
struct TokenFile {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: u64,
}

fn token_path() -> PathBuf {
    config_dir().join("token.json")
}

fn load_token_file() -> Option<TokenFile> {
    let text = std::fs::read_to_string(token_path()).ok()?;
    let tf: TokenFile = serde_json::from_str(&text).ok()?;
    if tf.access_token.is_empty() {
        None
    } else {
        Some(tf)
    }
}

fn save_token_file(tf: &TokenFile) {
    let _ = std::fs::create_dir_all(config_dir());
    if let Ok(text) = serde_json::to_string_pretty(tf) {
        let _ = std::fs::write(token_path(), text);
    }
}

fn oauth_client() -> Res<Client> {
    Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("http client: {e}"))
}

fn post_form(http: &Client, url: &str, params: &[(&str, &str)]) -> Res<Value> {
    let resp = http
        .post(url)
        .form(params)
        .send()
        .map_err(|e| format!("сеть: {e}"))?;
    let text = resp.text().map_err(|e| format!("сеть: {e}"))?;
    serde_json::from_str(&text)
        .map_err(|_| format!("ответ OAuth: {}", text.chars().take(200).collect::<String>()))
}

fn token_from_value(v: &Value, old_refresh: Option<String>) -> Option<TokenFile> {
    let access = v.get("access_token")?.as_str()?.to_string();
    Some(TokenFile {
        access_token: access,
        refresh_token: v
            .get("refresh_token")
            .and_then(|x| x.as_str())
            .map(String::from)
            .or(old_refresh),
        expires_at: now_unix() + v.get("expires_in").and_then(|x| x.as_u64()).unwrap_or(0),
    })
}

fn refresh_token(http: &Client, refresh: &str) -> Res<TokenFile> {
    let v = post_form(
        http,
        &format!("{OAUTH_BASE}/token"),
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
            ("client_id", OAUTH_CLIENT_ID),
            ("client_secret", OAUTH_CLIENT_SECRET),
        ],
    )?;
    token_from_value(&v, Some(refresh.to_string())).ok_or_else(|| {
        v.get("error_description")
            .and_then(|x| x.as_str())
            .unwrap_or("не удалось продлить вход")
            .to_string()
    })
}

fn device_flow(http: &Client) -> Res<String> {
    let id = device_id();
    let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into());
    let name = format!("yam-radio ({host})");
    let v = post_form(
        http,
        &format!("{OAUTH_BASE}/device/code"),
        &[
            ("client_id", OAUTH_CLIENT_ID),
            ("device_id", &id),
            ("device_name", &name),
            ("scope", SCOPE),
        ],
    )?;
    let device_code = v
        .get("device_code")
        .and_then(|x| x.as_str())
        .ok_or_else(|| {
            v.get("error_description")
                .and_then(|x| x.as_str())
                .unwrap_or("Яндекс не выдал код входа")
                .to_string()
        })?
        .to_string();
    let user_code = v
        .get("user_code")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    let mut interval = v.get("interval").and_then(|x| x.as_u64()).unwrap_or(5).max(1);
    let expires_in = v.get("expires_in").and_then(|x| x.as_u64()).unwrap_or(300);

    println!("\n=== Вход в аккаунт Яндекс Музыки ===");
    println!("Откройте https://ya.ru/device и введите код: {user_code}");
    println!("Жду подтверждения...");
    let deadline = Instant::now() + Duration::from_secs(expires_in);
    loop {
        let v = post_form(
            http,
            &format!("{OAUTH_BASE}/token"),
            &[
                ("grant_type", "device_code"),
                ("code", &device_code),
                ("client_id", OAUTH_CLIENT_ID),
                ("client_secret", OAUTH_CLIENT_SECRET),
            ],
        )
        .unwrap_or_else(|_| json!({}));
        if let Some(tf) = token_from_value(&v, None) {
            let access = tf.access_token.clone();
            save_token_file(&tf);
            return Ok(access);
        }
        match v.get("error").and_then(|x| x.as_str()) {
            Some("authorization_pending") | None => {}
            Some("slow_down") => interval += 5,
            Some(_) => {
                return Err(v
                    .get("error_description")
                    .and_then(|x| x.as_str())
                    .unwrap_or("вход не удался")
                    .to_string())
            }
        }
        if Instant::now() >= deadline {
            return Err("таймаут ожидания подтверждения входа".into());
        }
        std::thread::sleep(Duration::from_secs(interval));
    }
}

/// Вход только по аккаунту: сохранённый токен → refresh → device flow.
/// Гостевого/анонимного режима нет.
fn obtain_token(http: &Client, override_token: Option<String>) -> Res<String> {
    if let Some(t) = override_token {
        if !t.trim().is_empty() {
            return Ok(t.trim().to_string());
        }
    }
    if let Some(tf) = load_token_file() {
        if tf.expires_at > now_unix() + 120 {
            return Ok(tf.access_token);
        }
        if let Some(refresh) = tf.refresh_token.clone() {
            match refresh_token(http, &refresh) {
                Ok(fresh) => {
                    let access = fresh.access_token.clone();
                    save_token_file(&fresh);
                    return Ok(access);
                }
                Err(e) => eprintln!("Не удалось продлить вход ({e}), запускаю вход заново..."),
            }
        }
    }
    device_flow(http)
}

// ---------- API ----------

fn id_str(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

fn str_of(v: &Value, key: &str) -> String {
    v.get(key).and_then(|x| x.as_str()).unwrap_or_default().to_string()
}

fn short(s: &str) -> String {
    s.chars().take(200).collect()
}

struct Api {
    http: Client,
    token: String,
}

struct TrackFull {
    full_id: String,
    title: String,
    artists: String,
    duration_ms: u64,
}

impl TrackFull {
    fn duration_sec(&self) -> f64 {
        self.duration_ms as f64 / 1000.0
    }
}

struct Batch {
    session_id: String,
    batch_id: String,
    tracks: Vec<TrackFull>,
}

fn parse_track(v: &Value) -> Option<TrackFull> {
    let id = id_str(v.get("id"))?;
    let title = v.get("title")?.as_str()?.to_string();
    let album = v
        .get("albums")
        .and_then(|a| a.as_array())
        .and_then(|a| a.first());
    let album_id = album.and_then(|a| id_str(a.get("id")));
    let full_id = match &album_id {
        Some(album) => format!("{id}:{album}"),
        None => id,
    };
    let artists = v
        .get("artists")
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.get("name").and_then(|n| n.as_str()))
                .collect::<Vec<_>>()
                .join(" / ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "?".to_string());
    Some(TrackFull {
        full_id,
        title,
        artists,
        duration_ms: v
            .get("durationMs")
            .and_then(|d| d.as_u64().or_else(|| d.as_f64().map(|f| f as u64)))
            .unwrap_or(0),
    })
}

fn parse_batch(v: &Value, fallback_session: &str) -> Batch {
    let session_id = id_str(v.get("radioSessionId")).unwrap_or_else(|| fallback_session.to_string());
    let tracks = v
        .get("sequence")
        .and_then(|s| s.as_array())
        .map(|arr| arr.iter().filter_map(|item| parse_track(item.get("track")?)).collect())
        .unwrap_or_default();
    Batch {
        session_id,
        batch_id: str_of(v, "batchId"),
        tracks,
    }
}

/// Тело фидбека сессии ротора: radioStarted / trackStarted / trackFinished / skip.
fn session_event(
    kind: &str,
    track: Option<&str>,
    played: Option<f64>,
    length: Option<f64>,
    batch_id: &str,
    from: &str,
) -> Value {
    let mut event = json!({ "type": kind, "timestamp": iso_now() });
    if kind == "radioStarted" {
        event["from"] = json!(from);
    }
    if let Some(t) = track {
        event["trackId"] = json!(t);
    }
    if let Some(p) = played {
        event["totalPlayedSeconds"] = json!(p);
    }
    if let Some(l) = length {
        event["trackLengthSeconds"] = json!(l);
    }
    let mut body = json!({ "event": event, "from": from });
    if !batch_id.is_empty() && kind != "radioStarted" {
        body["batchId"] = json!(batch_id);
    }
    body
}

fn rotor_from(station: &str) -> String {
    if station == WAVE_SEED {
        WAVE_FROM.to_string()
    } else {
        format!("desktop-radio-{}-default", station.replace(':', "-"))
    }
}

fn xml_tag<'a>(xml: &'a str, name: &str) -> Res<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml
        .find(&open)
        .ok_or_else(|| format!("нет <{name}> в download-info"))?
        + open.len();
    let end = xml[start..]
        .find(&close)
        .ok_or_else(|| format!("нет </{name}>"))?
        + start;
    Ok(&xml[start..end])
}

/// Прямая ссылка `get-mp3` из XML download-info (подпись md5 — как у оригинала).
fn direct_mp3(xml: &str) -> Res<String> {
    let host = xml_tag(xml, "host")?;
    let path = xml_tag(xml, "path")?;
    let ts = xml_tag(xml, "ts")?;
    let sg = xml_tag(xml, "s")?;
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    let sign = md5_hex(format!("{MP3_SALT}{trimmed}{sg}").as_bytes());
    Ok(format!("https://{host}/get-mp3/{sign}/{ts}{path}"))
}

impl Api {
    fn req_as(&self, method: Method, path_or_url: &str, client_hdr: &str) -> RequestBuilder {
        let url = if path_or_url.starts_with("https://") || path_or_url.starts_with("http://") {
            path_or_url.to_string()
        } else {
            format!("{API_BASE}{path_or_url}")
        };
        let trusted = token_allowed(&url);
        let mut rb = self
            .http
            .request(method, url)
            .header("X-Yandex-Music-Client", client_hdr);
        if trusted && !self.token.is_empty() {
            rb = rb.header("Authorization", format!("OAuth {}", self.token));
        }
        rb
    }

    fn desktop_req(&self, method: Method, path: &str) -> RequestBuilder {
        self.req_as(method, path, DESKTOP_CLIENT)
            .header("X-Yandex-Music-Device", device_header())
            .header("X-Yandex-Music-Without-Invocation-Info", "1")
    }

    fn send_raw(&self, rb: RequestBuilder) -> Res<Value> {
        let resp = rb.send().map_err(|e| format!("сеть: {e}"))?;
        let status = resp.status();
        let text = resp.text().map_err(|e| format!("сеть: {e}"))?;
        if !status.is_success() {
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| {
                    v.pointer("/error/message")
                        .or_else(|| v.pointer("/error/name"))
                        .and_then(|m| m.as_str())
                        .map(String::from)
                })
                .unwrap_or_else(|| short(&text));
            return Err(format!("HTTP {status}: {msg}"));
        }
        let v: Value =
            serde_json::from_str(&text).map_err(|_| format!("HTTP {status}: {}", short(&text)))?;
        Ok(v.get("result").cloned().unwrap_or(v))
    }

    fn get_android(&self, path: &str, query: &[(&str, &str)]) -> Res<Value> {
        self.send_raw(self.req_as(Method::GET, path, ANDROID_CLIENT).query(query))
    }

    fn session_req(&self, path: &str, body: &Value) -> Res<Value> {
        self.send_raw(self.desktop_req(Method::POST, path).json(body))
    }

    /// (uid, login, есть ли подписка) — проверка, что токен жив.
    fn account(&self) -> Res<(String, String, bool)> {
        let v = self.get_android("/account/status", &[])?;
        let acc = v.get("account").ok_or("в ответе нет account")?;
        let uid = id_str(acc.get("uid")).ok_or("Яндекс не узнал токен — нужно войти заново")?;
        Ok((
            uid,
            str_of(acc, "login"),
            v.pointer("/plus/hasPlus").and_then(|x| x.as_bool()).unwrap_or(false),
        ))
    }

    /// Настройки «Моей волны» (сиды setting…), выбранные в любом клиенте.
    fn wave_setting_seeds(&self) -> Res<Vec<String>> {
        let v = self.get_android("/rotor/wave/last", &[])?;
        let seeds: Vec<String> = v
            .get("seeds")
            .and_then(|s| s.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let (settings, rest): (Vec<String>, Vec<String>) = seeds
            .into_iter()
            .partition(|s| s.starts_with("setting"));
        if rest == [WAVE_SEED.to_string()] {
            Ok(settings)
        } else {
            Ok(Vec::new())
        }
    }

    fn new_session(&self, station: &str, seeds: &[String]) -> Res<Batch> {
        let mut all: Vec<String> = seeds.to_vec();
        if station == WAVE_SEED {
            if let Ok(extra) = self.wave_setting_seeds() {
                for s in extra {
                    if !all.contains(&s) {
                        all.push(s);
                    }
                }
            }
        }
        let body = json!({
            "seeds": all,
            "includeTracksInResponse": true,
            "includeWaveModel": true,
            "interactive": true,
        });
        let v = self.session_req("/rotor/session/new", &body)?;
        Ok(parse_batch(&v, ""))
    }

    fn session_tracks(&self, session_id: &str, queue: &[String]) -> Res<Batch> {
        let body = json!({ "queue": queue });
        let v = self.session_req(&format!("/rotor/session/{session_id}/tracks"), &body)?;
        Ok(parse_batch(&v, session_id))
    }

    fn session_feedback(&self, session_id: &str, body: &Value) -> Res<()> {
        self.session_req(&format!("/rotor/session/{session_id}/feedback/"), body)
            .map(|_| ())
    }

    fn send_event(
        &self,
        session_id: &str,
        batch_id: &str,
        station: &str,
        kind: &str,
        track: Option<&str>,
        played: Option<f64>,
        length: Option<f64>,
    ) {
        let from = rotor_from(station);
        let body = session_event(kind, track, played, length, batch_id, &from);
        if let Err(e) = self.session_feedback(session_id, &body) {
            eprintln!("  [warn] feedback {kind}: {e}");
        }
    }

    /// Прямая MP3-ссылка трека (full_id вида "trackId:albumId").
    fn stream_url(&self, full_id: &str) -> Res<String> {
        let v = self.get_android(&format!("/tracks/{full_id}/download-info"), &[])?;
        let arr = v.as_array().ok_or("пустой download-info")?;
        let mut best: Option<&Value> = None;
        let mut best_rate: i64 = -1;
        for it in arr {
            if it.get("preview").and_then(|x| x.as_bool()) == Some(true) {
                continue;
            }
            let rate = it
                .get("bitrateInKbps")
                .and_then(|x| x.as_i64())
                .unwrap_or(0);
            if rate > best_rate {
                best_rate = rate;
                best = Some(it);
            }
        }
        let pick = best.or_else(|| arr.first()).ok_or("нет вариантов загрузки")?;
        let info_url = pick
            .get("downloadInfoUrl")
            .and_then(|x| x.as_str())
            .ok_or("нет downloadInfoUrl")?;
        if !token_allowed(info_url) {
            return Err("download-info: адрес не на сервере Яндекса".into());
        }
        let resp = self
            .req_as(Method::GET, info_url, ANDROID_CLIENT)
            .send()
            .map_err(|e| format!("сеть: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("download-info HTTP {}", resp.status()));
        }
        let xml = resp.text().map_err(|e| format!("сеть: {e}"))?;
        direct_mp3(&xml)
    }

    fn download_bytes(&self, url: &str) -> Res<Vec<u8>> {
        let resp = self.http.get(url).send().map_err(|e| format!("сеть: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        resp.bytes().map(|b| b.to_vec()).map_err(|e| format!("сеть: {e}"))
    }

    fn like(&self, uid: &str, full_id: &str, like: bool) -> Res<()> {
        let path = if like {
            format!("/users/{uid}/likes/tracks/add-multiple")
        } else {
            format!("/users/{uid}/dislikes/tracks/add-multiple")
        };
        self.send_raw(
            self.req_as(Method::POST, &path, ANDROID_CLIENT)
                .form(&[("track-ids", full_id)]),
        )
        .map(|_| ())
    }

    fn stations_list(&self) -> Res<Vec<(String, String)>> {
        let v = self.get_android("/rotor/stations/list", &[("language", "ru")])?;
        let arr: Vec<Value> = if let Some(a) = v.as_array() {
            a.clone()
        } else if let Some(a) = v.get("stations").and_then(|x| x.as_array()) {
            a.clone()
        } else {
            Vec::new()
        };
        let mut out = Vec::new();
        for item in &arr {
            let st = item.get("station").cloned().unwrap_or_else(|| item.clone());
            let ty = st.pointer("/id/type").and_then(|x| x.as_str()).unwrap_or("");
            let tag = st.pointer("/id/tag").and_then(|x| x.as_str()).unwrap_or("");
            if ty.is_empty() {
                continue;
            }
            let mut name = str_of(item, "customName");
            if name.is_empty() {
                name = str_of(item, "rupTitle");
            }
            if name.is_empty() {
                name = str_of(&st, "name");
            }
            out.push((format!("{ty}:{tag}"), name));
        }
        Ok(out)
    }
}

// ---------- радио ----------

fn fmt_clock(sec: f64) -> String {
    let s = sec.max(0.0) as u64;
    format!("{:02}:{:02}", s / 60, s % 60)
}

fn seeds_of(station: &str) -> Vec<String> {
    station.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

enum PlayOutcome {
    Finished(f64),
    Skipped(f64),
    Quit(f64),
}

fn play_track(
    api: &Api,
    uid: &Option<String>,
    bytes: Vec<u8>,
    track: &TrackFull,
    key_rx: &std::sync::mpsc::Receiver<String>,
) -> PlayOutcome {
    let (_stream, handle) = match rodio::OutputStream::try_default() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("  [warn] нет звукового устройства: {e}");
            return PlayOutcome::Skipped(0.0);
        }
    };
    let sink = match rodio::Sink::try_new(&handle) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("  [warn] sink: {e}");
            return PlayOutcome::Skipped(0.0);
        }
    };
    let source = match rodio::Decoder::new(Cursor::new(bytes)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("  [warn] декодер: {e}");
            return PlayOutcome::Skipped(0.0);
        }
    };
    sink.append(source);
    let started = Instant::now();
    loop {
        if sink.empty() {
            return PlayOutcome::Finished(started.elapsed().as_secs_f64());
        }
        match key_rx.try_recv() {
            Ok(cmd) => match cmd.as_str() {
                "q" => {
                    sink.stop();
                    return PlayOutcome::Quit(started.elapsed().as_secs_f64());
                }
                "" => {
                    sink.stop();
                    return PlayOutcome::Skipped(started.elapsed().as_secs_f64());
                }
                "l" | "d" => {
                    if let Some(uidv) = uid {
                        let like = cmd == "l";
                        match api.like(uidv, &track.full_id, like) {
                            Ok(()) => println!("  [{}] {}", if like { "нравится" } else { "не нравится" }, track.title),
                            Err(e) => println!("  [ошибка лайка] {e}"),
                        }
                    }
                }
                _ => {}
            },
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                std::thread::sleep(Duration::from_millis(150));
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                sink.stop();
                return PlayOutcome::Quit(started.elapsed().as_secs_f64());
            }
        }
    }
}

fn run_radio(api: &Api, uid: Option<String>, station: &str, url_only: bool) -> Res<()> {
    let seeds = seeds_of(station);
    let first = api.new_session(station, &seeds)?;
    let mut session_id = first.session_id.clone();
    let mut batch_id = first.batch_id.clone();
    let mut pending: VecDeque<TrackFull> = first.tracks.into_iter().collect();
    api.send_event(&session_id, &batch_id, station, "radioStarted", None, None, None);

    let (key_tx, key_rx) = std::sync::mpsc::channel::<String>();
    if !url_only {
        std::thread::spawn(move || {
            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                match line {
                    Ok(l) => {
                        if key_tx.send(l.trim().to_ascii_lowercase()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
    }

    println!("\nСтанция {station:?}. Enter — следующий, l — нравится, d — не нравится, q — выход\n");
    let mut recent_set: HashSet<String> = HashSet::new();
    let mut recent_queue: VecDeque<String> = VecDeque::new();
    let mut played_ids: Vec<String> = Vec::new();
    let mut number = 0u64;

    'outer: loop {
        // Следующий неотыгранный трек из пачки (с окном дедупа).
        let track = loop {
            if pending.is_empty() {
                let queue: Vec<String> = played_ids
                    .iter()
                    .rev()
                    .take(10)
                    .rev()
                    .cloned()
                    .collect();
                match api.session_tracks(&session_id, &queue) {
                    Ok(b) => {
                        session_id = b.session_id;
                        batch_id = b.batch_id;
                        pending = b.tracks.into_iter().collect();
                    }
                    Err(e) => {
                        eprintln!("  сессия недоступна ({e}), начинаю новую...");
                        let b = api.new_session(station, &seeds)?;
                        session_id = b.session_id;
                        batch_id = b.batch_id;
                        pending = b.tracks.into_iter().collect();
                        api.send_event(&session_id, &batch_id, station, "radioStarted", None, None, None);
                    }
                }
                continue;
            }
            let t = pending.pop_front().expect("pending non-empty");
            if recent_set.contains(&t.full_id) {
                continue;
            }
            if recent_queue.len() >= DEDUP_WINDOW {
                if let Some(old) = recent_queue.pop_front() {
                    recent_set.remove(&old);
                }
            }
            recent_queue.push_back(t.full_id.clone());
            recent_set.insert(t.full_id.clone());
            break t;
        };

        number += 1;
        println!(
            "\n[{number}] {} — {} ({})",
            track.artists,
            track.title,
            fmt_clock(track.duration_sec())
        );
        api.send_event(
            &session_id,
            &batch_id,
            station,
            "trackStarted",
            Some(&track.full_id),
            None,
            None,
        );
        played_ids.push(track.full_id.clone());
        if played_ids.len() > 200 {
            played_ids.drain(..100);
        }

        let url = match api.stream_url(&track.full_id) {
            Ok(u) => u,
            Err(e) => {
                eprintln!("  нет ссылки на стрим ({e}), пропускаю");
                api.send_event(&session_id, &batch_id, station, "skip", Some(&track.full_id), Some(0.0), Some(track.duration_sec()));
                continue 'outer;
            }
        };
        if url_only {
            println!("{url}");
            api.send_event(
                &session_id,
                &batch_id,
                station,
                "trackFinished",
                Some(&track.full_id),
                Some(track.duration_sec()),
                Some(track.duration_sec()),
            );
            continue 'outer;
        }
        let bytes = match api.download_bytes(&url) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("  ошибка загрузки ({e}), пропускаю");
                api.send_event(&session_id, &batch_id, station, "skip", Some(&track.full_id), Some(0.0), Some(track.duration_sec()));
                continue 'outer;
            }
        };
        match play_track(api, &uid, bytes, &track, &key_rx) {
            PlayOutcome::Finished(played) => {
                api.send_event(&session_id, &batch_id, station, "trackFinished", Some(&track.full_id), Some(played), Some(track.duration_sec()));
            }
            PlayOutcome::Skipped(played) => {
                api.send_event(&session_id, &batch_id, station, "skip", Some(&track.full_id), Some(played), Some(track.duration_sec()));
            }
            PlayOutcome::Quit(played) => {
                api.send_event(&session_id, &batch_id, station, "skip", Some(&track.full_id), Some(played), Some(track.duration_sec()));
                break 'outer;
            }
        }
    }
    println!("Пока!");
    Ok(())
}

// ---------- main ----------

const USAGE: &str = "yam-radio — радио Яндекс Музыки (вход только по аккаунту)\n\n\
  --station <seed>   станция, по умолчанию user:onyourwave («Моя волна»)\n\
                     пример: --station genre:jazz (список: --list-stations)\n\
  --list-stations    список станций и выход\n\
  --check            smoke-тест без звука: вход → сессия → ссылка на стрим\n\
  --url-only         не играть звук, печатать прямые ссылки на mp3\n\
  --token <oauth>    использовать готовый OAuth-токен вместо входа по коду\n\
  Enter — следующий трек, l — нравится, d — не нравится, q — выход";

fn real_main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut station = WAVE_SEED.to_string();
    let mut list_only = false;
    let mut check_only = false;
    let mut url_only = false;
    let mut token_override: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                println!("{USAGE}");
                return 0;
            }
            "--list-stations" => list_only = true,
            "--check" => check_only = true,
            "--url-only" => url_only = true,
            "--station" => {
                if i + 1 < args.len() {
                    i += 1;
                    station = args[i].clone();
                }
            }
            "--token" => {
                if i + 1 < args.len() {
                    i += 1;
                    token_override = Some(args[i].clone());
                }
            }
            other => eprintln!("неизвестный аргумент: {other} (подсказка: --help)"),
        }
        i += 1;
    }

    let oauth = match oauth_client() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ошибка: {e}");
            return 1;
        }
    };
    let token = match obtain_token(&oauth, token_override) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("ошибка входа: {e}");
            return 1;
        }
    };
    let http = match Client::builder().timeout(Duration::from_secs(30)).build() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ошибка: {e}");
            return 1;
        }
    };
    let api = Api { http, token };

    let account = api.account().ok();
    if let Some((_, login, plus)) = &account {
        println!("Аккаунт: {login}, подписка: {}", if *plus { "есть" } else { "нет (превью 30 сек)" });
    }
    let uid = account.map(|(u, _, _)| u);

    if list_only {
        return match api.stations_list() {
            Ok(list) => {
                for (seed, name) in list {
                    println!("{seed}\t{name}");
                }
                0
            }
            Err(e) => {
                eprintln!("ошибка: {e}");
                1
            }
        };
    }

    let seeds = seeds_of(&station);
    if check_only {
        return match api.new_session(&station, &seeds) {
            Ok(batch) => match batch.tracks.first() {
                Some(t) => {
                    println!("трек: {} — {} ({})", t.artists, t.title, t.full_id);
                    match api.stream_url(&t.full_id) {
                        Ok(_) => {
                            println!("stream url: OK");
                            0
                        }
                        Err(e) => {
                            eprintln!("ошибка ссылки на стрим: {e}");
                            1
                        }
                    }
                }
                None => {
                    eprintln!("сессия вернула пустую пачку треков");
                    1
                }
            },
            Err(e) => {
                eprintln!("ошибка сессии ротора: {e}");
                1
            }
        };
    }

    match run_radio(&api, uid, &station, url_only) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("ошибка: {e} (станции: --list-stations)");
            1
        }
    }
}

fn main() {
    std::process::exit(real_main());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_mp3_signs_with_salt() {
        let xml = "<download-info><host>storage.mds.yandex.net</host><path>/x/y</path><ts>1700000000</ts><s>abc</s></download-info>";
        let sign = md5_hex(format!("{MP3_SALT}x/yabc").as_bytes());
        assert_eq!(
            direct_mp3(xml).unwrap(),
            format!("https://storage.mds.yandex.net/get-mp3/{sign}/1700000000/x/y")
        );
    }

    #[test]
    fn iso_format() {
        let s = iso_now();
        assert_eq!(s.len(), 24, "{s}");
        assert!(s.ends_with('Z') && s.contains('T'), "{s}");
    }

    #[test]
    fn session_event_shape() {
        let started = session_event("radioStarted", None, None, None, "batch1", "desktop-radio-genre-rock-default");
        assert_eq!(started["event"]["type"], "radioStarted");
        assert_eq!(started["event"]["from"], "desktop-radio-genre-rock-default");
        assert!(started.get("batchId").is_none(), "{started}");
        let fin = session_event("trackFinished", Some("123:456"), Some(42.0), Some(200.0), "batch1", "desktop-radio-genre-rock-default");
        assert_eq!(fin["event"]["trackId"], "123:456");
        assert_eq!(fin["event"]["totalPlayedSeconds"], 42.0);
        assert_eq!(fin["batchId"], "batch1");
    }

    #[test]
    fn parse_batch_reads_session() {
        let v = json!({
            "radioSessionId": "sess1",
            "batchId": "b1",
            "sequence": [
                {"type": "track", "track": {"id": 123, "title": "Song", "durationMs": 200000,
                    "artists": [{"name": "A"}, {"name": "B"}], "albums": [{"id": 456}]}}
            ]
        });
        let b = parse_batch(&v, "");
        assert_eq!(b.session_id, "sess1");
        assert_eq!(b.batch_id, "b1");
        assert_eq!(b.tracks.len(), 1);
        assert_eq!(b.tracks[0].full_id, "123:456");
        assert_eq!(b.tracks[0].artists, "A / B");
    }

    #[test]
    fn rotor_from_values() {
        assert_eq!(rotor_from(WAVE_SEED), WAVE_FROM);
        assert_eq!(rotor_from("genre:rock"), "desktop-radio-genre-rock-default");
    }
}
