//! YamRadio — графический плеер Яндекс Радио (radio.yandex.ru) на Rust.
//!
//! Новый сервис «Радио» — агрегатор живых FM-станций. Работает без
//! авторизации и без подписки: список станций, ссылки на HLS-потоки и
//! метаданные текущего трека отдаёт публичный API
//! `radio.api.music.yandex.ru/radio/v1/*`. Поток — HLS (MPEG-TS/AAC):
//! сегменты разбирает собственный TS-демультиплексор в ADTS, декодирует
//! symphonia (AAC), играет rodio. Графика — egui/eframe (glow).

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use eframe::egui;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CodecParameters, Decoder, DecoderOptions};
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::default::codecs::AacDecoder;
use symphonia::default::formats::AdtsReader;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const API_BASE: &str = "https://radio.api.music.yandex.ru/radio";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
const DEFAULT_REGION: &str = "russia";
const BUFFER_CAP: usize = 6 * 1024 * 1024;

type Res<T> = Result<T, String>;

fn http_client() -> Res<Client> {
    Client::builder()
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(10))
        .user_agent(UA)
        .build()
        .map_err(|e| format!("http: {e}"))
}

fn str_of(v: &Value, key: &str) -> String {
    v.get(key).and_then(|x| x.as_str()).unwrap_or_default().to_string()
}

/// Картинки Яндекса отдают шаблон с `%%` вместо размера (например, `200x200`).
/// Относительные адреса вида `avatars.yandex.net/...` — дополняем до https.
fn sized_image(raw: &str, size: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let s = raw.replace("%%", size);
    if s.starts_with("http") {
        s
    } else {
        format!("https://{s}")
    }
}

fn resolve_url(base: &str, rel: &str) -> String {
    if rel.starts_with("http://") || rel.starts_with("https://") {
        return rel.to_string();
    }
    if let Some(stripped) = rel.strip_prefix('/') {
        // origin + rel
        if let Some(i) = base.find("://") {
            if let Some(j) = base[i + 3..].find('/') {
                return format!("{}{}", &base[..i + 3 + j], rel);
            }
        }
        return format!("https://{stripped}");
    }
    let no_query = base.split('?').next().unwrap_or(base);
    match no_query.rfind('/') {
        Some(i) => format!("{}{}", &no_query[..=i], rel),
        None => rel.to_string(),
    }
}

fn fmt_clock(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}", s / 60, s % 60)
}

// ---------- API радио (без авторизации) ----------

#[derive(Clone)]
struct StationItem {
    slug: String,
    name: String,
    logo_url: String,
    logo_big_url: String,
}

#[derive(Clone)]
struct StreamItem {
    slug: String,
    short_slug: String,
    name: String,
    compact_name: String,
    logo_url: String,
}

#[derive(Clone)]
struct TrackMeta {
    track_id: String,
    title: String,
    artist: String,
    cover_url: String,
}

fn api_get(client: &Client, path: &str) -> Res<Value> {
    let resp = client
        .get(format!("{API_BASE}{path}"))
        .header("Accept", "application/json")
        .send()
        .map_err(|e| format!("сеть: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {} ({path})", resp.status()));
    }
    resp.json::<Value>().map_err(|e| format!("json: {e}"))
}

fn parse_logo(v: &Value) -> String {
    sized_image(&str_of(v, "logo"), "200x200")
}

fn parse_logo_sized(v: &Value, size: &str) -> String {
    sized_image(&str_of(v, "logo"), size)
}

fn fetch_regions(client: &Client) -> Res<Vec<(String, String)>> {
    let v = api_get(client, "/v1/regions")?;
    let mut out: Vec<(String, String)> = v
        .get("cities")
        .and_then(|c| c.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let slug = str_of(c, "slug");
                    if slug.is_empty() {
                        None
                    } else {
                        Some((slug, str_of(c, "name")))
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    // Закреплённые города API уже ставит первыми; «Россия» — отдельным пунктом в начало списка нет,
    // регион россии добавляем сами, если его нет среди городов.
    if !out.iter().any(|(s, _)| s == DEFAULT_REGION) {
        out.insert(0, (DEFAULT_REGION.to_string(), "Россия".to_string()));
    }
    Ok(out)
}

fn fetch_stations(client: &Client, region: &str) -> Res<Vec<StationItem>> {
    let v = api_get(client, &format!("/v1/stations?userRegion={region}"))?;
    Ok(v.get("stations")
        .and_then(|s| s.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| {
                    let slug = str_of(s, "slug");
                    if slug.is_empty() {
                        return None;
                    }
                    Some(StationItem {
                        slug,
                        name: str_of(s, "name"),
                        logo_url: s.get("cardInfo").map(parse_logo).unwrap_or_default(),
                        logo_big_url: s
                            .get("cardInfo")
                            .map(|c| parse_logo_sized(c, "400x400"))
                            .unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default())
}

/// Возвращает (потоки станции, shortSlug потока по умолчанию).
fn fetch_station_detail(client: &Client, slug: &str, region: &str) -> Res<(Vec<StreamItem>, Option<String>, String)> {
    let v = api_get(client, &format!("/v1/stations/{slug}?userRegion={region}"))?;
    let streams = v
        .get("streams")
        .and_then(|s| s.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| {
                    let full = str_of(s, "slug");
                    if full.is_empty() {
                        return None;
                    }
                    Some(StreamItem {
                        slug: full,
                        short_slug: str_of(s, "shortSlug"),
                        name: str_of(s, "name"),
                        compact_name: str_of(s, "compactName"),
                        logo_url: {
                            let l = parse_logo(s);
                            if l.is_empty() {
                                s.get("cardInfo").map(parse_logo).unwrap_or_default()
                            } else {
                                l
                            }
                        },
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let default_short = v.get("userDefaultStreamSlug").and_then(|x| x.as_str()).map(String::from);
    let description = strip_html(
        v.get("cardInfo")
            .and_then(|c| c.get("description"))
            .and_then(|d| d.as_str())
            .unwrap_or(""),
    );
    Ok((streams, default_short, description))
}

fn fetch_stream_url(client: &Client, station_slug: &str, stream_slug: &str) -> Res<String> {
    let v = api_get(
        client,
        &format!("/v1/stations/{station_slug}/streams/{stream_slug}/url"),
    )?;
    let url = v.get("url").and_then(|u| u.as_str()).unwrap_or_default().to_string();
    if url.is_empty() {
        Err("API не вернул ссылку на поток".into())
    } else {
        Ok(url)
    }
}

fn fetch_recently_played(client: &Client, station_slug: &str, stream_slug: &str) -> Option<TrackMeta> {
    let v = api_get(
        client,
        &format!("/v1/stations/{station_slug}/streams/{stream_slug}/recently-played"),
    )
    .ok()?;
    let first = v.get("tracks")?.as_array()?.first()?;
    let track = first.get("track")?;
    let mut cover = sized_image(&str_of(track, "yandexCover"), "400x400");
    if cover.is_empty() {
        cover = str_of(track, "externalCover");
    }
    Some(TrackMeta {
        track_id: {
            let id = str_of(track, "trackId");
            if id.is_empty() {
                let ts = first.get("timestamp").and_then(|t| t.as_i64()).unwrap_or(0);
                format!("ts:{ts}")
            } else {
                id
            }
        },
        title: str_of(track, "title"),
        artist: str_of(track, "artist"),
        cover_url: cover,
    })
}

// ---------- HLS: плейлисты ----------

struct Variant {
    bandwidth: u64,
    codecs: String,
    url: String,
}

fn parse_master_playlist(text: &str) -> Vec<Variant> {
    let mut out = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let mut bw = 0u64;
            let mut codecs = String::new();
            for part in rest.split(',') {
                if let Some(v) = part.strip_prefix("BANDWIDTH=") {
                    bw = v.trim().parse().unwrap_or(0);
                } else if let Some(v) = part.strip_prefix("CODECS=\"") {
                    codecs = v.trim_end_matches('"').to_string();
                }
            }
            if let Some(uri) = lines.by_ref().find(|l| {
                let l = l.trim();
                !l.is_empty() && !l.starts_with('#')
            }) {
                out.push(Variant { bandwidth: bw, codecs, url: uri.trim().to_string() });
            }
        }
    }
    out
}

fn pick_variant(variants: &[Variant]) -> Option<&Variant> {
    variants
        .iter()
        .filter(|v| v.codecs.contains("mp4a.40.2"))
        .max_by_key(|v| v.bandwidth)
        .or_else(|| variants.iter().max_by_key(|v| v.bandwidth))
}

struct MediaPlaylist {
    media_seq: u64,
    target: u64,
    segments: Vec<(u64, String)>,
}

fn parse_media_playlist(text: &str) -> MediaPlaylist {
    let mut media_seq = 0u64;
    let mut target = 4u64;
    let mut segments = Vec::new();
    let mut seq: Option<u64> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_seq = v.trim().parse().unwrap_or(0);
            seq = Some(media_seq);
        } else if let Some(v) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            target = v.trim().parse().unwrap_or(4).max(1);
        } else if line.starts_with("#EXTINF") {
            if seq.is_none() {
                seq = Some(media_seq);
            }
        } else if !line.is_empty() && !line.starts_with('#') {
            if let Some(s) = seq {
                segments.push((s, line.to_string()));
                seq = Some(s + 1);
            }
        }
    }
    MediaPlaylist { media_seq, target, segments }
}

// ---------- минимальный MPEG-TS демультиплексор -> ADTS ----------

struct TsDemuxer {
    buf: Vec<u8>,
    pmt_pid: Option<u16>,
    audio_pid: Option<u16>,
    /// Сколько байт данных осталось в текущем PES-пакете (usize::MAX — без ограничения).
    pes_left: usize,
}

impl Default for TsDemuxer {
    fn default() -> Self {
        Self { buf: Vec::new(), pmt_pid: None, audio_pid: None, pes_left: usize::MAX }
    }
}

impl TsDemuxer {
    fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        loop {
            if self.buf.is_empty() {
                break;
            }
            if self.buf[0] != 0x47 {
                // Ресинхронизация: ищем 0x47, за которым через 188 байт тоже 0x47.
                let mut found = None;
                for i in 1..self.buf.len() {
                    if self.buf[i] == 0x47 && (i + 188 >= self.buf.len() || self.buf[i + 188] == 0x47) {
                        found = Some(i);
                        break;
                    }
                }
                match found {
                    Some(i) => {
                        self.buf.drain(..i);
                    }
                    None => {
                        if self.buf.len() > 188 {
                            let keep = self.buf.len() - 187;
                            self.buf.drain(..keep);
                        }
                        break;
                    }
                }
                continue;
            }
            if self.buf.len() < 188 {
                break;
            }
            let pkt: Vec<u8> = self.buf.drain(..188).collect();
            self.handle_packet(&pkt, &mut out);
        }
        out
    }

    fn handle_packet(&mut self, p: &[u8], out: &mut Vec<u8>) {
        let pusi = p[1] & 0x40 != 0;
        let pid = (((p[1] & 0x1F) as u16) << 8) | p[2] as u16;
        let afc = (p[3] >> 4) & 3;
        if afc == 2 {
            return; // только adaptation field, полезной нагрузки нет
        }
        let mut off = 4usize;
        if afc == 3 {
            off += 1 + p[4] as usize;
        }
        if off >= 188 {
            return;
        }
        let payload = &p[off..];

        if pid == 0 {
            // PAT: pointer_field, далее секции; записи по 4 байта после заголовка секции (8 байт).
            if payload.is_empty() {
                return;
            }
            let start = 1 + payload[0] as usize;
            if start + 12 > payload.len() {
                return;
            }
            let sec_len = (((payload[start + 1] & 0x0F) as usize) << 8) | payload[start + 2] as usize;
            let end = (start + 3 + sec_len.saturating_sub(4)).min(payload.len()); // без CRC
            let mut i = start + 8;
            while i + 4 <= end {
                let prog = u16::from_be_bytes([payload[i], payload[i + 1]]);
                let ppid = (((payload[i + 2] & 0x1F) as u16) << 8) | payload[i + 3] as u16;
                if prog != 0 {
                    self.pmt_pid = Some(ppid);
                }
                i += 4;
            }
            return;
        }

        if Some(pid) == self.pmt_pid {
            // PMT: после заголовка секции (8) PCR PID (2), program_info_length (2), далее стримы по 5 байт.
            if payload.is_empty() {
                return;
            }
            let start = 1 + payload[0] as usize;
            if start + 12 > payload.len() {
                return;
            }
            let sec_len = (((payload[start + 1] & 0x0F) as usize) << 8) | payload[start + 2] as usize;
            let end = (start + 3 + sec_len.saturating_sub(4)).min(payload.len());
            let prog_info_len =
                (((payload[start + 10] & 0x0F) as usize) << 8) | payload[start + 11] as usize;
            let mut j = start + 12 + prog_info_len;
            while j + 5 <= end {
                let st = payload[j];
                let epid = (((payload[j + 1] & 0x1F) as u16) << 8) | payload[j + 2] as u16;
                // 0x0F = AAC ADTS, 0x11 = AAC LATM, 0x03/0x04 = MP1/MP2 (на всякий случай)
                if matches!(st, 0x0F | 0x11 | 0x03 | 0x04) && self.audio_pid.is_none() {
                    self.audio_pid = Some(epid);
                }
                j += 5;
            }
            return;
        }

        if Some(pid) == self.audio_pid {
            if pusi && payload.len() >= 9 && payload[0] == 0 && payload[1] == 0 && payload[2] == 1 {
                // Начало PES-пакета: заголовок 9 байт + header_data_length, далее данные;
                // PES_packet_length ограничивает данные (хвост TS-пакета — паддинг нулями).
                let pes_len = u16::from_be_bytes([payload[4], payload[5]]) as usize;
                let hdr_data_len = payload[8] as usize;
                let start = 9 + hdr_data_len;
                self.pes_left = if pes_len == 0 {
                    usize::MAX
                } else {
                    pes_len.saturating_sub(3 + hdr_data_len)
                };
                if start < payload.len() {
                    let take = self.pes_left.min(payload.len() - start);
                    out.extend_from_slice(&payload[start..start + take]);
                    self.pes_left -= take;
                }
            } else if pusi {
                self.pes_left = usize::MAX;
                out.extend_from_slice(payload);
            } else {
                let take = self.pes_left.min(payload.len());
                out.extend_from_slice(&payload[..take]);
                self.pes_left -= take;
            }
        }
    }
}

// ---------- разделяемый буфер ADTS между загрузчиком HLS и декодером ----------

struct SharedState {
    buf: VecDeque<u8>,
    stopped: bool,
    error: Option<String>,
}

struct Shared {
    state: Mutex<SharedState>,
    cond: Condvar,
}

impl Shared {
    fn new() -> Self {
        Self {
            state: Mutex::new(SharedState { buf: VecDeque::new(), stopped: false, error: None }),
            cond: Condvar::new(),
        }
    }
    fn push(&self, bytes: &[u8]) {
        let mut st = self.state.lock().unwrap();
        st.buf.extend(bytes.iter().copied());
        self.cond.notify_all();
    }
    fn len(&self) -> usize {
        self.state.lock().unwrap().buf.len()
    }
    fn stop_with(&self, error: Option<String>) {
        let mut st = self.state.lock().unwrap();
        st.stopped = true;
        if error.is_some() {
            st.error = error;
        }
        self.cond.notify_all();
    }
    fn error(&self) -> Option<String> {
        self.state.lock().unwrap().error.clone()
    }
}

struct SharedReader {
    shared: Arc<Shared>,
}

impl Read for SharedReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut st = self.shared.state.lock().unwrap();
        loop {
            if !st.buf.is_empty() {
                let n = out.len().min(st.buf.len());
                for slot in out.iter_mut().take(n) {
                    *slot = st.buf.pop_front().unwrap();
                }
                return Ok(n);
            }
            if st.stopped {
                return Ok(0);
            }
            let (guard, _timeout) =
                self.shared.cond.wait_timeout(st, Duration::from_secs(5)).unwrap();
            st = guard;
        }
    }
}

impl Seek for SharedReader {
    fn seek(&mut self, _pos: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "live stream"))
    }
}

impl MediaSource for SharedReader {
    fn is_seekable(&self) -> bool {
        false
    }
    fn byte_len(&self) -> Option<u64> {
        None
    }
}

// ---------- загрузчик HLS-потока ----------

/// Один сегмент HLS -> байты ADTS для декодера.
/// MPEG-TS сегменты (EMG и др.) идут через TsDemuxer; сырые .aac сегменты
/// (ГПМ: Камеди Радио, Авторадио, Энерджи) начинаются с ID3v2-заголовка,
/// который срезаем, дальше — чистый ADTS.
fn segment_payload(bytes: &[u8], demuxer: &mut TsDemuxer) -> Vec<u8> {
    if bytes.first() == Some(&0x47) {
        return demuxer.feed(bytes);
    }
    let mut start = 0usize;
    if bytes.len() >= 10 && &bytes[0..3] == b"ID3" {
        let size = (((bytes[6] & 0x7F) as usize) << 21)
            | (((bytes[7] & 0x7F) as usize) << 14)
            | (((bytes[8] & 0x7F) as usize) << 7)
            | ((bytes[9] & 0x7F) as usize);
        start = 10 + size + if bytes[5] & 0x10 != 0 { 10 } else { 0 };
    }
    if start < bytes.len() {
        bytes[start..].to_vec()
    } else {
        Vec::new()
    }
}

fn http_text(client: &Client, url: &str) -> Res<String> {
    let resp = client.get(url).send().map_err(|e| format!("сеть: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {} ({url})", resp.status()));
    }
    resp.text().map_err(|e| format!("сеть: {e}"))
}

fn http_bytes(client: &Client, url: &str) -> Res<Vec<u8>> {
    let resp = client.get(url).send().map_err(|e| format!("сеть: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {} ({url})", resp.status()));
    }
    resp.bytes().map(|b| b.to_vec()).map_err(|e| format!("сеть: {e}"))
}

fn hls_worker(client: Client, master_url: String, shared: Arc<Shared>, stop: Arc<AtomicBool>, quality: String) {
    let run = |client: &Client, shared: &Shared, stop: &AtomicBool| -> Res<()> {
        let master_text = http_text(client, &master_url)?;
        let variants = parse_master_playlist(&master_text);
        let variant = pick_variant_quality(&variants, &quality).ok_or("в мастер-плейлисте нет вариантов аудио")?;
        let media_url = resolve_url(&master_url, &variant.url);
        let mut demuxer = TsDemuxer::default();
        let mut next_seq: Option<u64> = None;
        let mut failures = 0u32;
        while !stop.load(Ordering::Relaxed) {
            // Не даём буферу разрастись при паузе.
            while shared.len() > BUFFER_CAP && !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(300));
            }
            let text = match http_text(client, &media_url) {
                Ok(t) => t,
                Err(e) => {
                    failures += 1;
                    if failures > 6 {
                        return Err(format!("плейлист недоступен: {e}"));
                    }
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }
            };
            let pl = parse_media_playlist(&text);
            failures = 0;
            let first_seq = pl.media_seq;
            let mut ns = next_seq.unwrap_or(first_seq);
            if ns < first_seq {
                ns = first_seq; // отстали от живого края — прыгаем к началу окна
            }
            let mut downloaded = false;
            for (seq, uri) in &pl.segments {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if *seq < ns {
                    continue;
                }
                let seg_url = resolve_url(&media_url, uri);
                match http_bytes(client, &seg_url) {
                    Ok(bytes) => {
                        let adts = segment_payload(&bytes, &mut demuxer);
                        if !adts.is_empty() {
                            shared.push(&adts);
                        }
                        downloaded = true;
                        ns = seq + 1;
                    }
                    Err(e) => {
                        failures += 1;
                        if failures > 6 {
                            return Err(format!("сегмент недоступен: {e}"));
                        }
                        break;
                    }
                }
            }
            next_seq = Some(ns);
            if !downloaded {
                std::thread::sleep(Duration::from_secs((pl.target / 2).max(1)));
            } else {
                std::thread::sleep(Duration::from_millis(800));
            }
        }
        Ok(())
    };
    let result = run(&client, &shared, &stop);
    shared.stop_with(result.err());
}

// ---------- rodio Source поверх живого ADTS/AAC ----------

struct HlsSource {
    reader: AdtsReader,
    decoder: AacDecoder,
    samples: VecDeque<i16>,
    channels: u16,
    rate: u32,
}

impl HlsSource {
    fn new(shared: Arc<Shared>) -> Res<Self> {
        let mss = MediaSourceStream::new(
            Box::new(SharedReader { shared }),
            MediaSourceStreamOptions::default(),
        );
        let mut reader = AdtsReader::try_new(mss, &FormatOptions::default())
            .map_err(|e| format!("ADTS: {e}"))?;
        let params: CodecParameters = reader
            .tracks()
            .first()
            .map(|t| t.codec_params.clone())
            .ok_or("нет аудиодорожки в потоке")?;
        let decoder = AacDecoder::try_new(&params, &DecoderOptions::default())
            .map_err(|e| format!("AAC-декодер: {e}"))?;
        let channels = params.channels.map(|c| c.count() as u16).unwrap_or(2);
        let rate = params.sample_rate.unwrap_or(44100);
        Ok(Self { reader, decoder, samples: VecDeque::new(), channels, rate })
    }

    fn refill(&mut self) -> bool {
        for _ in 0..16 {
            match self.reader.next_packet() {
                Ok(packet) => match self.decoder.decode(&packet) {
                    Ok(decoded) => {
                        let mut sb = SampleBuffer::<i16>::new(decoded.capacity() as u64, *decoded.spec());
                        sb.copy_interleaved_ref(decoded);
                        self.samples.extend(sb.samples().iter().copied());
                        return !self.samples.is_empty();
                    }
                    Err(_) => continue, // битый пакет — пропускаем
                },
                Err(_) => return false,
            }
        }
        false
    }
}

impl Iterator for HlsSource {
    type Item = i16;
    fn next(&mut self) -> Option<i16> {
        if self.samples.is_empty() && !self.refill() {
            return None;
        }
        self.samples.pop_front()
    }
}

impl rodio::Source for HlsSource {
    fn current_frame_len(&self) -> Option<usize> {
        Some(self.samples.len() / self.channels.max(1) as usize)
    }
    fn channels(&self) -> u16 {
        self.channels
    }
    fn sample_rate(&self) -> u32 {
        self.rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

// ---------- системный трей ----------

struct TrayParts {
    icon: TrayIcon,
    play_item: MenuItem,
    title_item: MenuItem,
}

/// Иконка трея 64x64 RGBA, рисуется кодом: тёмный скруглённый квадрат,
/// оранжевый круг с белым треугольником play и три звуковые полоски.
fn make_tray_icon_rgba() -> (Vec<u8>, u32, u32) {
    let (w, h) = (64u32, 64u32);
    let mut px = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let mut col = (0u8, 0u8, 0u8, 0u8);
            let cx = (fx - 32.0).abs();
            let cy = (fy - 32.0).abs();
            let in_rrect = cx < 26.0 && cy < 26.0 && (cx < 20.0 || cy < 20.0 || (cx - 20.0).powi(2) + (cy - 20.0).powi(2) < 36.0);
            if in_rrect {
                col = (24, 24, 28, 255);
            }
            let dx = fx - 26.0;
            let dy = fy - 32.0;
            if dx * dx + dy * dy < 225.0 {
                col = (250, 140, 30, 255);
            }
            if fx > 21.0 && fx < 33.0 && (fy - 32.0).abs() < (33.0 - fx) * 0.62 {
                col = (255, 255, 255, 255);
            }
            for (bx, bh) in [(44.0f32, 10.0f32), (49.0, 16.0), (54.0, 22.0)] {
                if fx > bx - 1.5 && fx < bx + 1.5 && (fy - 32.0).abs() < bh {
                    col = (255, 255, 255, 255);
                }
            }
            let i = ((y * w + x) * 4) as usize;
            px[i] = col.0;
            px[i + 1] = col.1;
            px[i + 2] = col.2;
            px[i + 3] = col.3;
        }
    }
    (px, w, h)
}

fn create_tray() -> Option<TrayParts> {
    let menu = Menu::new();
    let title_item = MenuItem::new("Яндекс Радио", false, None);
    let play_item = MenuItem::with_id("play", "Играть", true, None);
    let stop_item = MenuItem::with_id("stop", "Стоп", true, None);
    let show_item = MenuItem::with_id("show", "Показать окно", true, None);
    let quit_item = MenuItem::with_id("quit", "Выход", true, None);
    menu.append_items(&[
        &title_item,
        &PredefinedMenuItem::separator(),
        &play_item,
        &stop_item,
        &show_item,
        &PredefinedMenuItem::separator(),
        &quit_item,
    ])
    .ok()?;
    let (rgba, w, h) = make_tray_icon_rgba();
    let icon = Icon::from_rgba(rgba, w, h).ok()?;
    let tray = TrayIconBuilder::new()
        .with_tooltip("Яндекс Радио")
        .with_icon(icon)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_menu_on_right_click(true)
        .build()
        .ok()?;
    Some(TrayParts { icon: tray, play_item, title_item })
}

// ---------- настройки, кэш каталога, каталог всех станций ----------

fn config_dir() -> std::path::PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.is_empty() {
            return std::path::PathBuf::from(appdata).join("yam-radio");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return std::path::PathBuf::from(home).join(".config").join("yam-radio");
        }
    }
    std::path::PathBuf::from(".yam-radio")
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Serialize, Deserialize, Clone)]
struct Settings {
    volume: f32,
    quality: String,
    autostart: bool,
    last_station: String,
    last_stream: String,
    favorites: Vec<String>,
    #[serde(default)]
    recent: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            volume: 0.8,
            quality: "auto".to_string(),
            autostart: false,
            last_station: String::new(),
            last_stream: String::new(),
            favorites: Vec::new(),
            recent: Vec::new(),
        }
    }
}

fn settings_path() -> std::path::PathBuf {
    config_dir().join("settings.json")
}

fn load_settings() -> Settings {
    let mut s: Settings = std::fs::read_to_string(settings_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    if !(0.0..=1.0).contains(&s.volume) {
        s.volume = 0.8;
    }
    if !matches!(s.quality.as_str(), "auto" | "high" | "mid" | "low") {
        s.quality = "auto".to_string();
    }
    s
}

fn save_settings(s: &Settings) {
    let _ = std::fs::create_dir_all(config_dir());
    if let Ok(text) = serde_json::to_string_pretty(s) {
        let _ = std::fs::write(settings_path(), text);
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct CatalogEntry {
    slug: String,
    station_slug: String,
    station_name: String,
    short_slug: String,
    name: String,
    compact_name: String,
    logo: String,
    theme_color: String,
    frequency: String,
    region_slug: String,
    region_name: String,
    genres: Vec<String>,
    listeners: i64,
}

#[derive(Serialize, Deserialize)]
struct CatalogCache {
    fetched_at: u64,
    entries: Vec<CatalogEntry>,
}

fn catalog_cache_path() -> std::path::PathBuf {
    config_dir().join("catalog.json")
}

fn load_catalog_cache() -> Option<(u64, Vec<CatalogEntry>)> {
    let text = std::fs::read_to_string(catalog_cache_path()).ok()?;
    let cache: CatalogCache = serde_json::from_str(&text).ok()?;
    if cache.entries.is_empty() {
        return None;
    }
    Some((cache.fetched_at, cache.entries))
}

fn save_catalog_cache(entries: &[CatalogEntry]) {
    let _ = std::fs::create_dir_all(config_dir());
    let cache = CatalogCache { fetched_at: now_unix(), entries: entries.to_vec() };
    if let Ok(text) = serde_json::to_string(&cache) {
        let _ = std::fs::write(catalog_cache_path(), text);
    }
}

fn pct_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn pick_variant_quality<'a>(variants: &'a [Variant], quality: &str) -> Option<&'a Variant> {
    match quality {
        "high" => variants
            .iter()
            .filter(|v| v.codecs.contains("mp4a.40.2"))
            .max_by_key(|v| v.bandwidth)
            .or_else(|| variants.iter().max_by_key(|v| v.bandwidth)),
        "mid" => variants
            .iter()
            .filter(|v| v.codecs.contains("mp4a.40.5"))
            .max_by_key(|v| v.bandwidth)
            .or_else(|| {
                let mut sorted: Vec<&Variant> = variants.iter().collect();
                sorted.sort_by_key(|v| v.bandwidth);
                sorted.get(sorted.len() / 2).copied()
            }),
        "low" => variants.iter().min_by_key(|v| v.bandwidth),
        _ => pick_variant(variants),
    }
}

fn strip_html(s: &str) -> String {
    let pre = s.replace("\u{3c}br\u{3e}", "\n").replace("\u{3c}br/\u{3e}", "\n").replace("\u{3c}br /\u{3e}", "\n");
    let mut out = String::new();
    let mut in_tag = false;
    for ch in pre.chars() {
        match ch {
            '\u{3c}' => in_tag = true,
            '\u{3e}' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .trim()
        .to_string()
}

fn fetch_genres(client: &Client) -> Vec<(String, String)> {
    let Ok(v) = api_get(client, "/v1/genres") else {
        return Vec::new();
    };
    v.get("genres")
        .and_then(|g| g.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|g| {
                    let slug = str_of(g, "slug");
                    if slug.is_empty() {
                        None
                    } else {
                        Some((slug, str_of(g, "name")))
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_region_streams(v: &Value, source_region: &str) -> Vec<CatalogEntry> {
    let Some(arr) = v.get("streams").and_then(|s| s.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for s in arr {
        let slug = str_of(s, "slug");
        if slug.is_empty() {
            continue;
        }
        let short_slug = str_of(s, "shortSlug");
        let compact = s.get("compactStation").cloned().unwrap_or(Value::Null);
        let card = s.get("cardInfo").cloned().unwrap_or(Value::Null);
        let station_slug = {
            let cs = str_of(&compact, "slug");
            if !cs.is_empty() {
                cs
            } else if !short_slug.is_empty() && slug.ends_with(&format!("-{short_slug}")) {
                slug[..slug.len() - short_slug.len() - 1].to_string()
            } else {
                slug.clone()
            }
        };
        let station_name = {
            let n = str_of(&compact, "name");
            if n.is_empty() {
                str_of(s, "name")
            } else {
                n
            }
        };
        let mut logo = parse_logo_sized(&compact, "200x200");
        if logo.is_empty() {
            logo = parse_logo_sized(&card, "200x200");
        }
        if logo.is_empty() {
            logo = sized_image(&str_of(s, "logo"), "200x200");
        }
        let theme_color = {
            let t = str_of(&compact, "themeColor");
            if t.is_empty() {
                str_of(&card, "themeColor")
            } else {
                t
            }
        };
        let frequency = match s.get("frequency") {
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::String(x)) => x.clone(),
            _ => String::new(),
        };
        let region_slug = {
            let r = s.pointer("/region/slug").and_then(|x| x.as_str()).unwrap_or("");
            if r.is_empty() {
                source_region.to_string()
            } else {
                r.to_string()
            }
        };
        let region_name = {
            let r = s.pointer("/region/name").and_then(|x| x.as_str()).unwrap_or("");
            if r.is_empty() {
                str_of(s, "compactName")
            } else {
                r.to_string()
            }
        };
        let genres: Vec<String> = s
            .get("genres")
            .and_then(|g| g.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|g| {
                        let slug = str_of(g, "slug");
                        if slug.is_empty() {
                            None
                        } else {
                            Some(slug)
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let listeners = s
            .pointer("/compactStation/listeners/count")
            .and_then(|c| c.as_i64())
            .unwrap_or(0);
        out.push(CatalogEntry {
            slug,
            station_slug,
            station_name,
            short_slug,
            name: str_of(s, "name"),
            compact_name: str_of(s, "compactName"),
            logo,
            theme_color,
            frequency,
            region_slug,
            region_name,
            genres,
            listeners,
        });
    }
    out
}

fn fetch_region_entries(client: &Client, region_slug: &str) -> Vec<CatalogEntry> {
    // Регионы отдают потоки постранично (russia — 271 стрим шестью страницами):
    // идём по hasNext/continueFrom до конца, иначе теряются локальные станции.
    let mut out = Vec::new();
    let mut continue_from: Option<String> = None;
    for _page in 0..20 {
        let mut path = format!("/v1/regions/{}/streams", pct_encode(region_slug));
        if let Some(tok) = &continue_from {
            path.push_str(&format!("?continueFrom={}", pct_encode(tok)));
        }
        let Ok(v) = api_get(client, &path) else {
            break;
        };
        out.extend(parse_region_streams(&v, region_slug));
        let has_next = v.get("hasNext").and_then(|x| x.as_bool()).unwrap_or(false);
        let next = v.get("continueFrom").and_then(|x| x.as_str()).map(|x| x.to_string());
        match (has_next, next) {
            (true, Some(tok)) if !tok.is_empty() => continue_from = Some(tok),
            _ => break,
        }
    }
    out
}

fn dedup_catalog(entries: Vec<CatalogEntry>) -> Vec<CatalogEntry> {
    fn score(e: &CatalogEntry) -> i32 {
        (e.region_slug == "russia") as i32 * 2
            + (!e.logo.is_empty()) as i32
            + (!e.genres.is_empty()) as i32
    }
    let mut map: HashMap<String, CatalogEntry> = HashMap::new();
    for e in entries {
        match map.get(&e.slug) {
            Some(old) if score(old) >= score(&e) => {}
            _ => {
                map.insert(e.slug.clone(), e);
            }
        }
    }
    let mut out: Vec<CatalogEntry> = map.into_values().collect();
    out.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.compact_name.cmp(&b.compact_name))
    });
    out
}

#[derive(Clone)]
struct BrandInfo {
    station_slug: String,
    name: String,
    logo: String,
    theme_color: String,
    genres: Vec<String>,
    listeners: i64,
    variant_indices: Vec<usize>,
}

fn build_brands(catalog: &[CatalogEntry]) -> Vec<BrandInfo> {
    let mut map: HashMap<String, BrandInfo> = HashMap::new();
    for (i, e) in catalog.iter().enumerate() {
        match map.get_mut(&e.station_slug) {
            Some(b) => {
                b.variant_indices.push(i);
                if e.region_slug == DEFAULT_REGION && !e.logo.is_empty() {
                    b.logo = e.logo.clone();
                } else if b.logo.is_empty() {
                    b.logo = e.logo.clone();
                }
                if b.theme_color.is_empty() && !e.theme_color.is_empty() {
                    b.theme_color = e.theme_color.clone();
                }
                if e.listeners > b.listeners {
                    b.listeners = e.listeners;
                }
                for g in &e.genres {
                    if !b.genres.contains(g) {
                        b.genres.push(g.clone());
                    }
                }
            }
            None => {
                map.insert(
                    e.station_slug.clone(),
                    BrandInfo {
                        station_slug: e.station_slug.clone(),
                        name: if e.station_name.is_empty() {
                            e.name.clone()
                        } else {
                            e.station_name.clone()
                        },
                        logo: e.logo.clone(),
                        theme_color: e.theme_color.clone(),
                        genres: e.genres.clone(),
                        listeners: e.listeners,
                        variant_indices: vec![i],
                    },
                );
            }
        }
    }
    let mut out: Vec<BrandInfo> = map.into_values().collect();
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

fn parse_hex_color(s: &str) -> Option<egui::Color32> {
    let hex = s.trim().strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some(egui::Color32::from_rgb(r, g, b))
}

fn darken(c: egui::Color32, num: u32, den: u32) -> egui::Color32 {
    let f = |v: u8| ((v as u32 * num / den) + 10) as u8;
    egui::Color32::from_rgb(f(c.r()), f(c.g()), f(c.b()))
}

fn bold_text(s: &str, size: f32) -> egui::RichText {
    egui::RichText::new(s).font(egui::FontId::new(size, egui::FontFamily::Name("noto-bold".into())))
}

// ---------- фоновые сообщения в GUI ----------

struct PlayerParts {
    sink: rodio::Sink,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
    shared: Arc<Shared>,
    station: String,
    stream: String,
}

enum Msg {
    Regions(Vec<(String, String)>),
    GenresIn(Vec<(String, String)>),
    CatalogStart { total: usize, parts: usize },
    RegionDone,
    CatalogChunk(Vec<CatalogEntry>),
    About { station: String, text: String },
    PlayerReady(Box<PlayerParts>),
    PlayerErr(String),
    Meta(Option<TrackMeta>),
    Bytes { key: String, bytes: Vec<u8> },
    Status(String),
    UserRegion(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Radio,
    Favorites,
    Settings,
}

#[derive(Clone, Copy, PartialEq)]
enum PlayState {
    Idle,
    Loading,
    Playing,
    Paused,
}

struct App {
    client: Client,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    output: Option<(rodio::OutputStream, rodio::OutputStreamHandle)>,
    regions: Vec<(String, String)>,
    region_filter: String,
    region_pref: String,
    auto_region: Option<String>,
    manual_region: bool,
    variant_override: Option<String>,
    tray_retry_at: Option<Instant>,
    regions_open: bool,
    region_search: String,
    genres_list: Vec<(String, String)>,
    genre_filter: String,
    catalog: Vec<CatalogEntry>,
    catalog_loading: bool,
    catalog_regions_done: usize,
    catalog_regions_total: usize,
    catalog_parts_done: usize,
    catalog_parts_total: usize,
    catalog_buffer: Vec<CatalogEntry>,
    brands: Vec<BrandInfo>,
    cache_at: u64,
    search: String,
    selected: Option<String>,
    tab: Tab,
    expanded: bool,
    favorites: HashSet<String>,
    settings: Settings,
    detail_desc: String,
    detail_station: String,
    about_cache: HashMap<String, String>,
    state: PlayState,
    player: Option<PlayerParts>,
    pending_station: String,
    pending_stream: String,
    now: Option<TrackMeta>,
    textures: HashMap<String, egui::TextureHandle>,
    logo_requested: HashSet<String>,
    tray: Option<TrayParts>,
    quitting: bool,
    tray_text: String,
    status: String,
    error: Option<String>,
    last_meta_poll: Instant,
    last_restart: Instant,
    listen_base: Duration,
    listen_started: Option<Instant>,
    autostart_pending: bool,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "noto".to_string(),
            egui::FontData::from_static(include_bytes!("../assets/fonts/NotoSans-Regular.ttf")).into(),
        );
        fonts.font_data.insert(
            "noto-bold".to_string(),
            egui::FontData::from_static(include_bytes!("../assets/fonts/NotoSans-Bold.ttf")).into(),
        );
        if let Some(fam) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            fam.insert(0, "noto".to_string());
        }
        fonts.families.insert(
            egui::FontFamily::Name("noto-bold".into()),
            vec!["noto-bold".to_string()],
        );
        cc.egui_ctx.set_fonts(fonts);

        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = egui::Color32::from_rgb(10, 10, 12);
        visuals.window_fill = egui::Color32::from_rgb(26, 26, 26);
        visuals.selection.bg_fill = egui::Color32::from_rgb(38, 38, 43);
        visuals.selection.stroke.color = egui::Color32::from_rgb(255, 233, 0);
        cc.egui_ctx.set_visuals(visuals);

        let client = http_client().expect("http client");
        let (tx, rx) = mpsc::channel::<Msg>();
        let output = rodio::OutputStream::try_default().ok();
        let settings = load_settings();
        let favorites: HashSet<String> = settings.favorites.iter().cloned().collect();
        let (cache_at, catalog) = load_catalog_cache().unwrap_or((0, Vec::new()));
        let brands = build_brands(&catalog);
        let mut app = Self {
            client,
            tx,
            rx,
            output,
            regions: Vec::new(),
            region_filter: "all".to_string(),
            region_pref: DEFAULT_REGION.to_string(),
            auto_region: None,
            manual_region: false,
            variant_override: None,
            tray_retry_at: None,
            regions_open: false,
            region_search: String::new(),
            genres_list: Vec::new(),
            genre_filter: String::new(),
            catalog,
            brands,
            catalog_loading: false,
            catalog_regions_done: 0,
            catalog_regions_total: 0,
            catalog_parts_done: 0,
            catalog_parts_total: 0,
            catalog_buffer: Vec::new(),
            cache_at,
            search: String::new(),
            selected: None,
            tab: Tab::Radio,
            expanded: false,
            favorites,
            settings,
            detail_desc: String::new(),
            detail_station: String::new(),
            about_cache: HashMap::new(),
            state: PlayState::Idle,
            player: None,
            pending_station: String::new(),
            pending_stream: String::new(),
            now: None,
            textures: HashMap::new(),
            logo_requested: HashSet::new(),
            tray: None,
            quitting: false,
            tray_text: String::new(),
            status: "Загрузка каталога станций…".to_string(),
            error: None,
            last_meta_poll: Instant::now() - Duration::from_secs(60),
            last_restart: Instant::now(),
            listen_base: Duration::ZERO,
            listen_started: None,
            autostart_pending: false,
        };
        if app.output.is_none() {
            app.error = Some("Нет звукового устройства".to_string());
        }
        app.autostart_pending = app.settings.autostart && !app.settings.last_stream.is_empty();
        if !app.catalog.is_empty() {
            app.status = format!("Станций в каталоге: {}", app.catalog.len());
        }
        // Восстановить последнюю станцию (без автозапуска — он ниже по флагу).
        let restore = if app.catalog.iter().any(|e| e.slug == app.settings.last_stream) {
            Some(app.settings.last_stream.clone())
        } else if app.catalog.iter().any(|e| e.slug == "europa-plus-russia") {
            Some("europa-plus-russia".to_string())
        } else {
            app.catalog.first().map(|e| e.slug.clone())
        };
        if let Some(slug) = restore {
            app.select_variant(&slug, false);
        }
        let tx2 = app.tx.clone();
        let client2 = app.client.clone();
        std::thread::spawn(move || {
            let _ = tx2.send(Msg::Regions(fetch_regions(&client2).unwrap_or_default()));
        });
        let tx3 = app.tx.clone();
        let client3 = app.client.clone();
        std::thread::spawn(move || {
            let _ = tx3.send(Msg::GenresIn(fetch_genres(&client3)));
        });
        let tx4 = app.tx.clone();
        let client4 = app.client.clone();
        std::thread::spawn(move || {
            let slug = api_get(&client4, "/v1/user/region")
                .ok()
                .and_then(|v| v.pointer("/region/slug").and_then(|x| x.as_str()).map(String::from))
                .unwrap_or_else(|| DEFAULT_REGION.to_string());
            let _ = tx4.send(Msg::UserRegion(slug));
        });
        app
    }

    fn region_name_for(&self, slug: &str) -> String {
        if slug == "all" {
            return "Все регионы".to_string();
        }
        if slug == DEFAULT_REGION {
            return "Россия".to_string();
        }
        self.regions
            .iter()
            .find(|(s, _)| s == slug)
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| slug.to_string())
    }

    fn genre_name(&self, slug: &str) -> String {
        self.genres_list
            .iter()
            .find(|(s, _)| s == slug)
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| slug.to_string())
    }

    fn spawn_catalog_refresh(&mut self) {
        if self.catalog_loading {
            return;
        }
        self.catalog_loading = true;
        self.catalog_regions_done = 0;
        self.catalog_regions_total = 0;
        self.catalog_parts_done = 0;
        self.catalog_parts_total = 0;
        self.catalog_buffer.clear();
        let tx = self.tx.clone();
        let client = self.client.clone();
        std::thread::spawn(move || {
            let regions = fetch_regions(&client).unwrap_or_default();
            let mut slugs: Vec<String> = regions.into_iter().map(|(s, _)| s).filter(|s| !s.is_empty()).collect();
            if !slugs.iter().any(|s| s == DEFAULT_REGION) {
                slugs.insert(0, DEFAULT_REGION.to_string());
            }
            let total = slugs.len();
            let workers = 8usize.min(total.max(1));
            let _ = tx.send(Msg::CatalogStart { total, parts: workers });
            let chunk_size = total.div_ceil(workers).max(1);
            let chunks: Vec<Vec<String>> = slugs.chunks(chunk_size).map(|c| c.to_vec()).collect();
            std::thread::scope(|scope| {
                for chunk in chunks {
                    let txc = tx.clone();
                    let clientc = client.clone();
                    scope.spawn(move || {
                        let mut entries = Vec::new();
                        for slug in &chunk {
                            entries.extend(fetch_region_entries(&clientc, slug));
                            let _ = txc.send(Msg::RegionDone);
                        }
                        let _ = txc.send(Msg::CatalogChunk(entries));
                    });
                }
            });
        });
    }

    fn spawn_logo(&mut self, key: String, url: String) {
        if url.is_empty() || self.textures.contains_key(&key) || self.logo_requested.contains(&key) {
            return;
        }
        self.logo_requested.insert(key.clone());
        let tx = self.tx.clone();
        let client = self.client.clone();
        std::thread::spawn(move || {
            if let Ok(bytes) = http_bytes(&client, &url) {
                let _ = tx.send(Msg::Bytes { key, bytes });
            }
        });
    }

    fn selected_brand(&self) -> Option<BrandInfo> {
        let slug = self.selected.as_ref()?;
        self.brands.iter().find(|b| &b.station_slug == slug).cloned()
    }

    fn brand_variant(&self, brand: &BrandInfo, pref: &str) -> Option<CatalogEntry> {
        let variants: Vec<&CatalogEntry> = brand
            .variant_indices
            .iter()
            .filter_map(|&i| self.catalog.get(i))
            .collect();
        variants
            .iter()
            .find(|e| e.region_slug == pref)
            .cloned()
            .or_else(|| variants.iter().find(|e| e.region_slug == DEFAULT_REGION).cloned())
            .or_else(|| variants.first().cloned())
            .cloned()
    }

    fn selected_entry(&self) -> Option<CatalogEntry> {
        let brand = self.selected_brand()?;
        if let Some(ov) = &self.variant_override {
            if let Some(e) = self.catalog.iter().find(|e| &e.slug == ov) {
                return Some(e.clone());
            }
        }
        self.brand_variant(&brand, &self.region_pref.clone())
    }

    fn select_brand(&mut self, station_slug: &str, play: bool) {
        let Some(brand) = self.brands.iter().find(|b| b.station_slug == station_slug).cloned() else {
            return;
        };
        self.selected = Some(station_slug.to_string());
        self.variant_override = None;
        let big = brand.logo.replace("200x200", "400x400");
        self.spawn_logo(format!("logobig:{station_slug}"), big);
        if let Some(desc) = self.about_cache.get(station_slug) {
            self.detail_desc = desc.clone();
            self.detail_station = station_slug.to_string();
        } else {
            self.detail_desc.clear();
            self.detail_station = station_slug.to_string();
            let tx = self.tx.clone();
            let client = self.client.clone();
            let station = station_slug.to_string();
            let region = self.region_pref.clone();
            std::thread::spawn(move || {
                let text = fetch_station_detail(&client, &station, &region)
                    .map(|(_, _, desc)| desc)
                    .unwrap_or_default();
                let _ = tx.send(Msg::About { station, text });
            });
        }
        if play {
            self.start_playback();
        }
    }

    fn select_variant(&mut self, variant_slug: &str, play: bool) {
        let Some(entry) = self.catalog.iter().find(|e| e.slug == variant_slug).cloned() else {
            return;
        };
        let station = entry.station_slug.clone();
        self.select_brand(&station, false);
        self.variant_override = Some(variant_slug.to_string());
        if play {
            self.start_playback();
        }
    }

    fn is_favorite_brand(&self, brand: &BrandInfo) -> bool {
        if self.favorites.contains(&brand.station_slug) {
            return true;
        }
        brand
            .variant_indices
            .iter()
            .any(|&i| self.favorites.contains(&self.catalog[i].slug))
    }

    fn toggle_favorite_brand(&mut self, station_slug: &str) {
        let Some(brand) = self.brands.iter().find(|b| b.station_slug == station_slug).cloned() else {
            return;
        };
        if self.is_favorite_brand(&brand) {
            self.favorites.remove(station_slug);
            for &i in &brand.variant_indices {
                let slug = self.catalog[i].slug.clone();
                self.favorites.remove(&slug);
            }
        } else {
            self.favorites.insert(station_slug.to_string());
        }
        self.settings.favorites = self.favorites.iter().cloned().collect();
        save_settings(&self.settings);
    }

    fn filtered_brands(&self) -> Vec<usize> {
        let needle = self.search.trim().to_lowercase();
        self.brands
            .iter()
            .enumerate()
            .filter(|(_, b)| {
                if self.tab == Tab::Favorites && !self.is_favorite_brand(b) {
                    return false;
                }
                if self.region_filter != "all"
                    && !b.variant_indices.iter().any(|&i| {
                        let e = &self.catalog[i];
                        e.region_slug == self.region_filter || e.region_slug == DEFAULT_REGION
                    })
                {
                    return false;
                }
                if !self.genre_filter.is_empty() && !b.genres.iter().any(|g| g == &self.genre_filter) {
                    return false;
                }
                if !needle.is_empty()
                    && !(b.name.to_lowercase().contains(&needle)
                        || b.variant_indices
                            .iter()
                            .any(|&i| self.catalog[i].compact_name.to_lowercase().contains(&needle)))
                {
                    return false;
                }
                true
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn start_playback(&mut self) {
        let Some(entry) = self.selected_entry() else {
            return;
        };
        if self.output.is_none() {
            self.error = Some("Нет звукового устройства".to_string());
            return;
        }
        self.stop_player();
        self.state = PlayState::Loading;
        self.error = None;
        self.status = format!("Подключение: {} ({})…", entry.name, entry.compact_name);
        self.pending_station = entry.station_slug.clone();
        self.pending_stream = entry.slug.clone();
        let tx = self.tx.clone();
        let client = self.client.clone();
        let volume = self.settings.volume;
        let quality = self.settings.quality.clone();
        let station = entry.station_slug.clone();
        let stream = entry.slug.clone();
        let handle = self.output.as_ref().unwrap().1.clone();
        std::thread::spawn(move || {
            let url = match fetch_stream_url(&client, &station, &stream) {
                Ok(u) => u,
                Err(e) => {
                    let _ = tx.send(Msg::PlayerErr(e));
                    return;
                }
            };
            let shared = Arc::new(Shared::new());
            let stop = Arc::new(AtomicBool::new(false));
            let worker = {
                let shared2 = shared.clone();
                let stop2 = stop.clone();
                let client2 = client.clone();
                std::thread::spawn(move || hls_worker(client2, url, shared2, stop2, quality))
            };
            let source = match HlsSource::new(shared.clone()) {
                Ok(s) => s,
                Err(e) => {
                    stop.store(true, Ordering::Relaxed);
                    shared.stop_with(Some(e.clone()));
                    let _ = tx.send(Msg::PlayerErr(e));
                    return;
                }
            };
            match rodio::Sink::try_new(&handle) {
                Ok(sink) => {
                    sink.set_volume(volume);
                    sink.append(source);
                    let _ = tx.send(Msg::PlayerReady(Box::new(PlayerParts {
                        sink,
                        stop,
                        worker: Some(worker),
                        shared,
                        station: station.clone(),
                        stream: stream.clone(),
                    })));
                }
                Err(e) => {
                    stop.store(true, Ordering::Relaxed);
                    shared.stop_with(Some(format!("звук: {e}")));
                    let _ = tx.send(Msg::PlayerErr(format!("звук: {e}")));
                }
            }
        });
    }

    fn stop_player(&mut self) {
        if let Some(mut p) = self.player.take() {
            p.stop.store(true, Ordering::Relaxed);
            p.shared.stop_with(None);
            p.sink.stop();
            if let Some(h) = p.worker.take() {
                let _ = h.join();
            }
        }
        if self.state == PlayState::Playing || self.state == PlayState::Paused {
            self.listen_base += self.listen_started.map(|t| t.elapsed()).unwrap_or_default();
            self.listen_started = None;
        }
        self.state = PlayState::Idle;
    }

    fn toggle_pause(&mut self) {
        let wanted = self.selected_entry().map(|e| e.slug);
        let playing_other = self
            .player
            .as_ref()
            .map(|p| wanted.as_deref() != Some(p.stream.as_str()))
            .unwrap_or(false);
        if playing_other {
            self.start_playback();
            return;
        }
        match self.state {
            PlayState::Playing => {
                if let Some(p) = &self.player {
                    p.sink.pause();
                }
                self.listen_base += self.listen_started.map(|t| t.elapsed()).unwrap_or_default();
                self.listen_started = None;
                self.state = PlayState::Paused;
            }
            PlayState::Paused => {
                if let Some(p) = &self.player {
                    p.sink.play();
                }
                self.listen_started = Some(Instant::now());
                self.state = PlayState::Playing;
            }
            _ => self.start_playback(),
        }
    }

    fn poll_meta(&mut self, force: bool) {
        if !force && self.last_meta_poll.elapsed() < Duration::from_secs(15) {
            return;
        }
        let (station, stream) = if self.player.is_some() || self.state == PlayState::Loading {
            (self.pending_station.clone(), self.pending_stream.clone())
        } else {
            match self.selected_entry() {
                Some(e) => (e.station_slug.clone(), e.slug.clone()),
                None => return,
            }
        };
        if station.is_empty() {
            return;
        }
        self.last_meta_poll = Instant::now();
        let tx = self.tx.clone();
        let client = self.client.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Meta(fetch_recently_played(&client, &station, &stream)));
        });
    }

    fn handle_msg(&mut self, ctx: &egui::Context, msg: Msg) {
        match msg {
            Msg::Regions(regions) => {
                self.regions = regions;
                let stale = self.cache_at == 0
                    || now_unix().saturating_sub(self.cache_at) > 86_400;
                if self.catalog.is_empty() || stale {
                    self.spawn_catalog_refresh();
                }
            }
            Msg::GenresIn(genres) => {
                self.genres_list = genres;
            }
            Msg::CatalogStart { total, parts } => {
                self.catalog_regions_total = total;
                self.catalog_parts_total = parts;
                self.catalog_regions_done = 0;
                self.catalog_parts_done = 0;
                self.catalog_buffer.clear();
                self.catalog_loading = true;
            }
            Msg::RegionDone => {
                self.catalog_regions_done = self.catalog_regions_done.saturating_add(1);
            }
            Msg::CatalogChunk(entries) => {
                self.catalog_buffer.extend(entries);
                self.catalog_parts_done += 1;
                if self.catalog_parts_total > 0 && self.catalog_parts_done >= self.catalog_parts_total {
                    self.catalog = dedup_catalog(std::mem::take(&mut self.catalog_buffer));
                    self.cache_at = now_unix();
                    save_catalog_cache(&self.catalog);
                    self.catalog_loading = false;
                    self.status = format!("Станций в каталоге: {}", self.catalog.len());
                    self.brands = build_brands(&self.catalog);
                    if let Some(sel) = &self.selected.clone() {
                        if !self.brands.iter().any(|b| &b.station_slug == sel) {
                            self.selected = None;
                        }
                    }
                }
            }
            Msg::About { station, text } => {
                if !text.is_empty() {
                    self.about_cache.insert(station.clone(), text.clone());
                }
                if self.detail_station == station {
                    self.detail_desc = text;
                }
            }
            Msg::PlayerReady(parts) => {
                if self.state != PlayState::Loading {
                    parts.stop.store(true, Ordering::Relaxed);
                    parts.shared.stop_with(None);
                    return;
                }
                self.settings.last_station = parts.station.clone();
                self.settings.last_stream = parts.stream.clone();
                {
                    let s = parts.stream.clone();
                    self.settings.recent.retain(|x| x != &s);
                    self.settings.recent.insert(0, s);
                    self.settings.recent.truncate(12);
                }
                save_settings(&self.settings);
                self.listen_base = Duration::ZERO;
                self.listen_started = Some(Instant::now());
                self.player = Some(*parts);
                self.state = PlayState::Playing;
                self.status = "В эфире".to_string();
                self.error = None;
                self.last_restart = Instant::now();
                self.poll_meta(true);
            }
            Msg::PlayerErr(e) => {
                self.state = PlayState::Idle;
                self.error = Some(e);
            }
            Msg::Meta(meta) => {
                if let Some(m) = meta {
                    let changed =
                        self.now.as_ref().map(|n| n.track_id.clone()) != Some(m.track_id.clone());
                    if changed {
                        let key = format!("meta:{}", m.track_id);
                        self.spawn_logo(key, m.cover_url.clone());
                    }
                    self.now = Some(m);
                }
            }
            Msg::Bytes { key, bytes } => {
                if let Ok(img) = image::load_from_memory(&bytes) {
                    let rgba = img.to_rgba8();
                    let (w, h) = rgba.dimensions();
                    let raw = rgba.into_raw();
                    let color = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &raw);
                    let tex = ctx.load_texture(&key, color, egui::TextureOptions::default());
                    if self.textures.len() > 48 {
                        self.textures.clear();
                    }
                    self.textures.insert(key, tex);
                }
            }
            Msg::UserRegion(slug) => {
                self.auto_region = Some(slug.clone());
                if !self.manual_region {
                    self.region_pref = slug;
                }
            }
            Msg::Status(s) => {
                self.status = s;
            }
        }
    }

    fn update_tray_texts(&mut self) {
        let Some(tray) = &self.tray else {
            return;
        };
        let entry = self.selected_entry();
        let station_disp = match &entry {
            Some(e) => format!("{} ({})", e.name, e.compact_name),
            None => "Яндекс Радио".to_string(),
        };
        let title_text = match &self.now {
            Some(m) => format!("♪ {} – {}", m.artist, m.title),
            None => station_disp.clone(),
        };
        let tip = match &self.now {
            Some(m) => format!("{station_disp} — {} – {}", m.artist, m.title),
            None => station_disp.clone(),
        };
        let play_label = match self.state {
            PlayState::Playing => "Пауза",
            PlayState::Loading => "Подключение…",
            _ => "Играть",
        };
        let cache_key = format!("{tip}\n{title_text}\n{play_label}");
        if cache_key != self.tray_text {
            self.tray_text = cache_key;
            let _ = tray.icon.set_tooltip(Some(tip.as_str()));
            tray.title_item.set_text(title_text.as_str());
            tray.play_item.set_text(play_label);
        }
    }

    fn listen_elapsed(&self) -> Duration {
        self.listen_base
            + if self.state == PlayState::Playing {
                self.listen_started.map(|t| t.elapsed()).unwrap_or_default()
            } else {
                Duration::ZERO
            }
    }

    fn playing_selected(&self) -> bool {
        match (&self.player, &self.selected) {
            (Some(p), Some(sel)) => &p.stream == sel,
            _ => false,
        }
    }

    fn tex_image(&self, ui: &mut egui::Ui, key: &str, size: f32) {
        if let Some(tex) = self.textures.get(key) {
            let img = egui::Image::new(egui::load::SizedTexture::new(tex.id(), tex.size_vec2()))
                .fit_to_exact_size(egui::vec2(size, size));
            ui.add(img);
        } else {
            ui.label("♪");
        }
    }

    fn subtitle_of(&self, e: &CatalogEntry) -> String {
        let mut parts: Vec<String> = vec![e.compact_name.clone()];
        if !e.frequency.is_empty() {
            parts.push(format!("{} FM", e.frequency));
        }
        if e.listeners > 0 {
            parts.push(format!("слушают: {}", e.listeners));
        }
        parts.join(" • ")
    }

    fn play_neighbor(&mut self, dir: i32) {
        let filtered = self.filtered_brands();
        if filtered.is_empty() {
            return;
        }
        let cur = self.selected.clone();
        let pos = cur
            .as_ref()
            .and_then(|s| filtered.iter().position(|&i| &self.brands[i].station_slug == s))
            .unwrap_or(0);
        let len = filtered.len() as i32;
        let next = if cur.is_some() {
            ((pos as i32 + dir).rem_euclid(len)) as usize
        } else {
            0
        };
        let station = self.brands[filtered[next]].station_slug.clone();
        self.select_brand(&station, true);
    }

    fn station_card(&mut self, ui: &mut egui::Ui, brand: &BrandInfo, card_w: f32) {
        let slug = brand.station_slug.clone();
        let key = format!("logo:{slug}");
        if !self.textures.contains_key(&key) {
            self.spawn_logo(key.clone(), brand.logo.clone());
        }
        let is_sel = self.selected.as_deref() == Some(slug.as_str());
        let is_playing = self.player.as_ref().map(|p| p.station == slug).unwrap_or(false);
        let theme = parse_hex_color(&brand.theme_color).unwrap_or(egui::Color32::from_rgb(38, 38, 43));
        let tile_w = (card_w - 16.0).max(40.0);
        let sub_entry = self.brand_variant(brand, &self.region_pref.clone());
        let subtitle = match &sub_entry {
            Some(e) => {
                let mut s = e.compact_name.clone();
                if !e.frequency.is_empty() {
                    s.push_str(&format!(" • {} FM", e.frequency));
                }
                s
            }
            None => brand.name.clone(),
        };
        // Клик по карточке регистрируем ДО контента: кнопки внутри (♥) рисуются позже
        // и остаются сверху по хит-тесту egui.
        let (card_rect, _) = ui.allocate_space(egui::vec2(card_w, card_w + 52.0));
        let card_click = ui.interact(card_rect, ui.id().with(&slug), egui::Sense::click());
        let mut tile_rect = egui::Rect::NOTHING;
        let mut fav_clicked = false;
        ui.allocate_ui_at_rect(card_rect, |ui| {
            egui::Frame::none()
                .fill(if is_sel {
                    egui::Color32::from_rgb(26, 26, 31)
                } else {
                    egui::Color32::TRANSPARENT
                })
                .stroke(if is_sel {
                    egui::Stroke::new(1.5, egui::Color32::from_rgb(255, 233, 0))
                } else {
                    egui::Stroke::NONE
                })
                .rounding(egui::Rounding::same(14.0))
                .inner_margin(egui::Margin::same(8.0))
                .show(ui, |ui| {
                    ui.set_width(card_w - 16.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        let tile = egui::Frame::none()
                            .fill(theme)
                            .rounding(egui::Rounding::same(12.0))
                            .inner_margin(egui::Margin::same(0.0))
                            .show(ui, |ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(tile_w, tile_w),
                                    egui::Layout::centered_and_justified(egui::Direction::TopDown),
                                    |ui| {
                                        self.tex_image(ui, &key, tile_w * 0.62);
                                    },
                                );
                            });
                        tile_rect = tile.response.rect;
                        ui.horizontal(|ui| {
                            ui.allocate_ui(egui::vec2((card_w - 52.0).max(30.0), 20.0), |ui| {
                                ui.add(egui::Label::new(bold_text(&brand.name, 14.0)).truncate());
                            });
                            let is_fav = self.is_favorite_brand(brand);
                            let col = if is_fav {
                                egui::Color32::from_rgb(255, 233, 0)
                            } else {
                                egui::Color32::from_rgb(120, 124, 132)
                            };
                            if ui
                                .add(
                                    egui::Button::new(egui::RichText::new("♥").color(col).size(16.0))
                                        .fill(egui::Color32::TRANSPARENT)
                                        .stroke(egui::Stroke::NONE),
                                )
                                .clicked()
                            {
                                fav_clicked = true;
                            }
                        });
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(subtitle)
                                    .small()
                                    .color(egui::Color32::from_rgb(150, 154, 162)),
                            )
                            .truncate(),
                        );
                    });
                });
            if is_playing {
                let painter = ui.painter_at(tile_rect);
                painter.circle_filled(
                    egui::pos2(tile_rect.min.x + 14.0, tile_rect.min.y + 14.0),
                    5.0,
                    egui::Color32::from_rgb(255, 60, 60),
                );
            }
            if card_click.hovered() && !is_playing {
                let painter = ui.painter_at(tile_rect);
                let center = egui::pos2(tile_rect.max.x - 26.0, tile_rect.max.y - 26.0);
                painter.circle_filled(center, 20.0, egui::Color32::WHITE);
                let pts = vec![
                    center + egui::vec2(-6.0, -7.0),
                    center + egui::vec2(-6.0, 7.0),
                    center + egui::vec2(8.0, 0.0),
                ];
                painter.add(egui::Shape::convex_polygon(
                    pts,
                    egui::Color32::BLACK,
                    egui::Stroke::NONE,
                ));
            }
        });
        if fav_clicked {
            self.toggle_favorite_brand(&slug);
        } else if card_click.clicked() {
            self.select_brand(&slug, true);
        }
    }

    fn grid_ui(&mut self, ui: &mut egui::Ui, filtered: &[usize]) {
        if filtered.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(60.0);
                ui.label(bold_text("Ничего не нашлось", 22.0));
                if self.tab == Tab::Favorites {
                    ui.label("Пока пусто — нажмите ♥ у станции в каталоге.");
                } else {
                    ui.label("Попробуйте изменить поиск, регион или жанр.");
                }
            });
            return;
        }
        let avail = ui.available_width();
        let cols = ((avail + 12.0) / 172.0).floor().clamp(2.0, 7.0) as usize;
        let gap = 12.0;
        let card_w = (avail - (cols - 1) as f32 * gap) / cols as f32;
        let row_h = card_w + 92.0;
        let rows = filtered.len().div_ceil(cols);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, row_h, rows, |ui, range| {
                for r in range {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for c in 0..cols {
                            let vi = r * cols + c;
                            if vi >= filtered.len() {
                                break;
                            }
                            let entry = self.brands[filtered[vi]].clone();
                            self.station_card(ui, &entry, card_w);
                        }
                    });
                    ui.add_space(18.0);
                }
            });
    }

    fn bottom_bar_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            match self.selected_entry() {
                Some(entry) => {
                    let slug = entry.slug.clone();
                    let (key, url) = if self.playing_selected() {
                        match &self.now {
                            Some(m) => (format!("meta:{}", m.track_id), m.cover_url.clone()),
                            None => (format!("logo:{slug}"), entry.logo.clone()),
                        }
                    } else {
                        (format!("logo:{slug}"), entry.logo.clone())
                    };
                    if !self.textures.contains_key(&key) {
                        self.spawn_logo(key.clone(), url);
                    }
                    let theme =
                        parse_hex_color(&entry.theme_color).unwrap_or(egui::Color32::from_rgb(38, 38, 43));
                    let resp = egui::Frame::none()
                        .fill(theme)
                        .rounding(egui::Rounding::same(10.0))
                        .inner_margin(egui::Margin::same(0.0))
                        .show(ui, |ui| {
                            ui.allocate_ui_with_layout(
                                egui::vec2(56.0, 56.0),
                                egui::Layout::centered_and_justified(egui::Direction::TopDown),
                                |ui| {
                                    self.tex_image(ui, &key, 40.0);
                                },
                            );
                        });
                    let cover_click =
                        ui.interact(resp.response.rect, ui.id().with("bottom-cover"), egui::Sense::click());
                    if cover_click.clicked() {
                        self.expanded = true;
                    }
                    ui.vertical(|ui| {
                        ui.set_width(210.0);
                        ui.add(egui::Label::new(bold_text(&entry.name, 15.0)).truncate());
                        let sub = if self.playing_selected() {
                            self.now
                                .as_ref()
                                .map(|m| format!("{} – {}", m.artist, m.title))
                                .unwrap_or_else(|| self.subtitle_of(&entry))
                        } else {
                            self.subtitle_of(&entry)
                        };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(sub)
                                    .small()
                                    .color(egui::Color32::from_rgb(155, 159, 168)),
                            )
                            .truncate(),
                        );
                    });
                    let is_fav = self.selected_brand().map(|b| self.is_favorite_brand(&b)).unwrap_or(false);
                    let col = if is_fav {
                        egui::Color32::from_rgb(255, 233, 0)
                    } else {
                        egui::Color32::from_rgb(150, 154, 162)
                    };
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new("♥").color(col).size(20.0))
                                .fill(egui::Color32::TRANSPARENT)
                                .stroke(egui::Stroke::NONE),
                        )
                        .clicked()
                    {
                        self.toggle_favorite_brand(&entry.station_slug);
                    }
                }
                None => {
                    ui.label(
                        egui::RichText::new("Выберите станцию в каталоге")
                            .color(egui::Color32::from_rgb(150, 154, 162)),
                    );
                }
            }

            let rem = ui.available_width();
            let space = ((rem - 210.0 - 330.0) / 2.0).max(10.0);
            ui.add_space(space);
            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::Button::new(egui::RichText::new("‹‹").size(20.0))
                            .fill(egui::Color32::TRANSPARENT)
                            .stroke(egui::Stroke::NONE)
                            .min_size(egui::vec2(40.0, 40.0)),
                    )
                    .clicked()
                {
                    self.play_neighbor(-1);
                }
                let playing = self.state == PlayState::Playing && self.playing_selected();
                let resp = round_icon_button(
                    ui,
                    if self.state == PlayState::Loading {
                        "…"
                    } else if playing {
                        "❚❚"
                    } else {
                        "▶"
                    },
                    54.0,
                    egui::Color32::from_rgb(255, 233, 0),
                    egui::Color32::BLACK,
                );
                if resp.clicked() && self.state != PlayState::Loading {
                    self.toggle_pause();
                }
                if ui
                    .add(
                        egui::Button::new(egui::RichText::new("››").size(20.0))
                            .fill(egui::Color32::TRANSPARENT)
                            .stroke(egui::Stroke::NONE)
                            .min_size(egui::vec2(40.0, 40.0)),
                    )
                    .clicked()
                {
                    self.play_neighbor(1);
                }
            });
            ui.add_space(space);

            if self.playing_selected() && self.state == PlayState::Playing {
                egui::Frame::none()
                    .fill(egui::Color32::from_rgb(220, 40, 40))
                    .rounding(egui::Rounding::same(6.0))
                    .inner_margin(egui::Margin::symmetric(8.0, 3.0))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new("LIVE")
                                .color(egui::Color32::WHITE)
                                .strong()
                                .size(11.0),
                        );
                    });
                ui.label(
                    egui::RichText::new(fmt_clock(self.listen_elapsed()))
                        .color(egui::Color32::from_rgb(155, 159, 168)),
                );
            }
            let vol_pct = (self.settings.volume * 100.0).round() as u32;
            ui.allocate_ui(egui::vec2(140.0, 24.0), |ui| {
                let resp = ui.add(
                    egui::Slider::new(&mut self.settings.volume, 0.0..=1.0)
                        .text(format!("{vol_pct}%")),
                );
                if resp.changed() {
                    save_settings(&self.settings);
                }
            });
            if let Some(p) = &self.player {
                p.sink.set_volume(self.settings.volume);
            }
            if self.selected.is_some() && ui.button("Во весь экран").clicked() {
                self.expanded = true;
            }
        });
    }

    fn render_expanded(&mut self, ctx: &egui::Context) {
        let Some(entry) = self.selected_entry() else {
            self.expanded = false;
            return;
        };
        let slug = entry.slug.clone();
        let theme = parse_hex_color(&entry.theme_color).unwrap_or(egui::Color32::from_rgb(250, 140, 30));
        let bg = darken(theme, 1, 4);
        let bg_top = darken(theme, 1, 3);
        egui::TopBottomPanel::top("exp-top")
            .frame(egui::Frame::none().fill(bg_top).inner_margin(egui::Margin::same(10.0)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui.button("‹ Назад").clicked() {
                        self.expanded = false;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(bold_text(&entry.name, 18.0));
                    });
                });
                gradient_strip(ui);
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(bg))
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(22.0);
                    let big_key = format!("logobig:{slug}");
                    if !self.textures.contains_key(&big_key) {
                        let big = entry.logo.replace("200x200", "400x400");
                        self.spawn_logo(big_key.clone(), big);
                    }
                    egui::Frame::none()
                        .fill(theme)
                        .rounding(egui::Rounding::same(20.0))
                        .inner_margin(egui::Margin::same(0.0))
                        .show(ui, |ui| {
                            ui.allocate_ui_with_layout(
                                egui::vec2(260.0, 260.0),
                                egui::Layout::centered_and_justified(egui::Direction::TopDown),
                                |ui| {
                                    self.tex_image(ui, &big_key, 190.0);
                                },
                            );
                        });
                    ui.add_space(16.0);
                    ui.label(bold_text(&entry.name, 34.0));
                    ui.label(
                        egui::RichText::new(self.subtitle_of(&entry))
                            .color(egui::Color32::from_rgb(195, 200, 210)),
                    );
                    ui.add_space(6.0);
                    if self.playing_selected() {
                        ui.horizontal(|ui| {
                            match self.state {
                                PlayState::Playing => {
                                    ui.label(egui::RichText::new("● LIVE").color(egui::Color32::RED).strong());
                                }
                                PlayState::Paused => {
                                    ui.label(
                                        egui::RichText::new("❚❚ ПАУЗА")
                                            .color(egui::Color32::from_rgb(255, 210, 90))
                                            .strong(),
                                    );
                                }
                                _ => {}
                            }
                            ui.label(format!("в эфире {}", fmt_clock(self.listen_elapsed())));
                        });
                    }
                    match &self.now {
                        Some(m) if self.playing_selected() => {
                            ui.label(bold_text(&m.title, 24.0));
                            ui.label(egui::RichText::new(m.artist.as_str()).size(18.0));
                        }
                        _ => {
                            ui.label("Нажмите «Слушать»");
                        }
                    }
                    ui.add_space(18.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 26.0;
                        // Избранное (серая круглая кнопка с подписью, как в официальном приложении).
                        ui.vertical(|ui| {
                            ui.set_width(84.0);
                            ui.vertical_centered(|ui| {
                                let is_fav = self.selected_brand().map(|b| self.is_favorite_brand(&b)).unwrap_or(false);
                                let col = if is_fav {
                                    egui::Color32::from_rgb(255, 233, 0)
                                } else {
                                    egui::Color32::WHITE
                                };
                                let r = round_icon_button(
                                    ui,
                                    "♥",
                                    54.0,
                                    egui::Color32::from_rgb(58, 58, 62),
                                    col,
                                );
                                ui.label(
                                    egui::RichText::new("Избранное")
                                        .small()
                                        .color(egui::Color32::from_rgb(200, 204, 212)),
                                );
                                if r.clicked() {
                                    self.toggle_favorite_brand(&entry.station_slug);
                                }
                            });
                        });
                        ui.vertical(|ui| {
                            ui.set_width(84.0);
                            ui.vertical_centered(|ui| {
                                let r = round_icon_button(
                                    ui,
                                    "‹‹",
                                    54.0,
                                    egui::Color32::from_rgb(58, 58, 62),
                                    egui::Color32::WHITE,
                                );
                                ui.label(
                                    egui::RichText::new("Предыдущая")
                                        .small()
                                        .color(egui::Color32::from_rgb(200, 204, 212)),
                                );
                                if r.clicked() {
                                    self.play_neighbor(-1);
                                }
                            });
                        });
                        // Главная жёлтая кнопка.
                        ui.vertical(|ui| {
                            ui.set_width(110.0);
                            ui.vertical_centered(|ui| {
                                let label = if self.state == PlayState::Loading {
                                    "…"
                                } else if self.state == PlayState::Playing && self.playing_selected() {
                                    "❚❚"
                                } else {
                                    "▶"
                                };
                                let r = round_icon_button(
                                    ui,
                                    label,
                                    76.0,
                                    egui::Color32::from_rgb(255, 233, 0),
                                    egui::Color32::BLACK,
                                );
                                ui.label(
                                    egui::RichText::new(
                                        if self.state == PlayState::Playing && self.playing_selected() {
                                            "Пауза"
                                        } else {
                                            "Слушать"
                                        },
                                    )
                                    .small()
                                    .color(egui::Color32::from_rgb(200, 204, 212)),
                                );
                                if r.clicked() && self.state != PlayState::Loading {
                                    self.toggle_pause();
                                }
                            });
                        });
                        ui.vertical(|ui| {
                            ui.set_width(84.0);
                            ui.vertical_centered(|ui| {
                                let r = round_icon_button(
                                    ui,
                                    "››",
                                    54.0,
                                    egui::Color32::from_rgb(58, 58, 62),
                                    egui::Color32::WHITE,
                                );
                                ui.label(
                                    egui::RichText::new("Следующая")
                                        .small()
                                        .color(egui::Color32::from_rgb(200, 204, 212)),
                                );
                                if r.clicked() {
                                    self.play_neighbor(1);
                                }
                            });
                        });
                    });
                    ui.add_space(10.0);
                    let vol_pct = (self.settings.volume * 100.0).round() as u32;
                    ui.allocate_ui(egui::vec2(300.0, 24.0), |ui| {
                        let resp = ui.add(
                            egui::Slider::new(&mut self.settings.volume, 0.0..=1.0)
                                .text(format!("Громкость {vol_pct}%")),
                        );
                        if resp.changed() {
                            save_settings(&self.settings);
                        }
                    });
                    if let Some(p) = &self.player {
                        p.sink.set_volume(self.settings.volume);
                    }
                    // Регионы этой станции + описание.
                    let brand: Vec<CatalogEntry> = self
                        .catalog
                        .iter()
                        .filter(|e| e.station_slug == entry.station_slug)
                        .cloned()
                        .collect();
                    if brand.len() > 1 {
                        ui.add_space(10.0);
                        ui.horizontal_wrapped(|ui| {
                            let mut clicked: Option<String> = None;
                            for b in &brand {
                                let sel = Some(&b.slug) == self.selected.as_ref();
                                if ui.selectable_label(sel, b.compact_name.as_str()).clicked() {
                                    clicked = Some(b.slug.clone());
                                }
                            }
                            if let Some(s) = clicked {
                                self.select_variant(&s, true);
                            }
                        });
                    }
                    if !self.detail_desc.is_empty() && self.detail_station == entry.station_slug {
                        ui.add_space(8.0);
                        ui.allocate_ui(egui::vec2(640.0, 100.0), |ui| {
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(self.detail_desc.as_str())
                                        .color(egui::Color32::from_rgb(185, 190, 200)),
                                );
                            });
                        });
                    }
                    ui.add_space(8.0);
                    ui.small("Esc — назад к каталогу • закрытие окна прячет приложение в трей, музыка играет в фоне");
                    if let Some(e) = &self.error {
                        ui.label(egui::RichText::new(e.as_str()).color(egui::Color32::LIGHT_RED));
                    }
                });
            });
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.expanded = false;
        }
    }

    fn settings_ui(&mut self, ui: &mut egui::Ui) {
        ui.label(bold_text("Настройки", 24.0));
        ui.add_space(10.0);
        egui::Frame::none()
            .fill(egui::Color32::from_rgb(26, 26, 26))
            .rounding(egui::Rounding::same(12.0))
            .inner_margin(egui::Margin::same(16.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(bold_text("Воспроизведение", 17.0));
                ui.label("Качество потока:");
                ui.horizontal(|ui| {
                    for (val, label) in [
                        ("auto", "Авто (лучшее)"),
                        ("high", "Высокое · 112k"),
                        ("mid", "Среднее · 64k"),
                        ("low", "Низкое · 32k"),
                    ] {
                        if ui
                            .selectable_value(&mut self.settings.quality, val.to_string(), label)
                            .changed()
                        {
                            save_settings(&self.settings);
                        }
                    }
                });
                ui.label("Применяется со следующего запуска станции.");
                ui.add_space(6.0);
                let vol_pct = (self.settings.volume * 100.0).round() as u32;
                let vol_resp = ui.add(
                    egui::Slider::new(&mut self.settings.volume, 0.0..=1.0)
                        .text(format!("Громкость {vol_pct}%"))
                        ,
                );
                if vol_resp.changed() {
                    save_settings(&self.settings);
                }
                if ui
                    .checkbox(&mut self.settings.autostart, "Запускать последнюю станцию при старте")
                    .changed()
                {
                    save_settings(&self.settings);
                }
            });
        ui.add_space(10.0);
        egui::Frame::none()
            .fill(egui::Color32::from_rgb(26, 26, 26))
            .rounding(egui::Rounding::same(12.0))
            .inner_margin(egui::Margin::same(16.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(bold_text("Каталог станций", 17.0));
                if self.catalog_loading {
                    let frac = if self.catalog_regions_total > 0 {
                        self.catalog_regions_done as f32 / self.catalog_regions_total as f32
                    } else {
                        0.0
                    };
                    ui.add(egui::ProgressBar::new(frac).text(format!(
                        "Загрузка по регионам: {}/{}",
                        self.catalog_regions_done, self.catalog_regions_total
                    )));
                } else {
                    ui.label(format!("В каталоге станций: {}", self.catalog.len()));
                }
                if ui.button("Обновить каталог (все регионы)").clicked() {
                    self.spawn_catalog_refresh();
                }
                ui.label("Каталог хранится локально и обновляется не чаще раза в сутки автоматически.");
            });
        ui.add_space(10.0);
        egui::Frame::none()
            .fill(egui::Color32::from_rgb(26, 26, 26))
            .rounding(egui::Rounding::same(12.0))
            .inner_margin(egui::Margin::same(16.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(bold_text("Приложение", 17.0));
                ui.label("YamRadio 0.5.1 — Яндекс Радио (radio.yandex.ru) на Rust/egui.");
                ui.label("Работает без входа в аккаунт и без подписки.");
                ui.label("Сворачивание в трей: даблклик по иконке возвращает окно, выход — пункт «Выход» в меню трея.");
                ui.label("Репозиторий: https://github.com/javidik/yandex-radio-rust");
                if ui.button("Проверить API").clicked() {
                    let tx = self.tx.clone();
                    let client = self.client.clone();
                    std::thread::spawn(move || {
                        let msg = match http_text(&client, &format!("{API_BASE}/v1/genres")) {
                            Ok(_) => "API доступен: список жанров получен.".to_string(),
                            Err(e) => format!("API недоступен: {e}"),
                        };
                        let _ = tx.send(Msg::Status(msg));
                    });
                }
                ui.label(self.status.as_str());
                if let Some(e) = &self.error {
                    ui.label(egui::RichText::new(e.as_str()).color(egui::Color32::LIGHT_RED));
                }
            });
    }
}


fn round_icon_button(ui: &mut egui::Ui, label: &str, size: f32, bg: egui::Color32, fg: egui::Color32) -> egui::Response {
    let resp = egui::Frame::none()
        .fill(bg)
        .rounding(egui::Rounding::same(100.0))
        .inner_margin(egui::Margin::symmetric(size * 0.34, size * 0.24))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(label).color(fg).size(size * 0.42).strong());
        });
    ui.interact(resp.response.rect, ui.id().with(label), egui::Sense::click())
}

fn gradient_strip(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 3.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let stops = [(255u8, 92u8, 77u8), (235, 70, 159), (131, 65, 239), (63, 104, 249)];
    let n = 28;
    for i in 0..n {
        let t = (i as f32) / (n - 1) as f32 * 3.0;
        let seg = (t.floor() as usize).min(2);
        let frac = t - seg as f32;
        let a = stops[seg];
        let b = stops[seg + 1];
        let lerp = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * frac).round() as u8;
        let col = egui::Color32::from_rgb(lerp(a.0, b.0), lerp(a.1, b.1), lerp(a.2, b.2));
        let x0 = rect.min.x + rect.width() * (i as f32) / (n as f32);
        let x1 = rect.min.x + rect.width() * ((i + 1) as f32) / (n as f32) + 1.0;
        painter.rect_filled(
            egui::Rect::from_min_max(egui::pos2(x0, rect.min.y), egui::pos2(x1, rect.max.y)),
            0.0,
            col,
        );
    }
}

fn nav_row(ui: &mut egui::Ui, text: &str, active: bool) -> egui::Response {
    let fill = if active {
        egui::Color32::from_rgb(32, 32, 38)
    } else {
        egui::Color32::TRANSPARENT
    };
    let resp = egui::Frame::none()
        .fill(fill)
        .rounding(egui::Rounding::same(8.0))
        .inner_margin(egui::Margin::symmetric(10.0, 0.0))
        .show(ui, |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 38.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    if active {
                        ui.label(bold_text(text, 15.0));
                    } else {
                        ui.label(
                            egui::RichText::new(text)
                                .size(15.0)
                                .color(egui::Color32::from_rgb(170, 174, 184)),
                        );
                    }
                },
            );
        });
    // Frame::show даёт response только с hover-sense: клик добавляем через interact.
    ui.interact(resp.response.rect, ui.id().with(text), egui::Sense::click())
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(msg) = self.rx.try_recv() {
            self.handle_msg(ctx, msg);
        }

        if self.autostart_pending && !self.catalog.is_empty() {
            self.autostart_pending = false;
            let target = self.settings.last_stream.clone();
            if self.catalog.iter().any(|e| e.slug == target) {
                self.select_variant(&target, true);
            }
        }

        // События трея: клик/даблклик показывает окно, меню управляет плеером.
        // Трей создаём лениво в первом update() — внутри уже работающего цикла сообщений.
        if self.tray.is_none()
            && self
                .tray_retry_at
                .map(|t| t.elapsed() > Duration::from_secs(5))
                .unwrap_or(true)
        {
            self.tray = create_tray();
            self.tray_retry_at = Some(Instant::now());
            if let Some(t) = &self.tray {
                let _ = t.icon.set_show_menu_on_right_click(true);
                let _ = t.icon.set_show_menu_on_left_click(false);
            }
        }
        if self.tray.is_some() {
            if let Ok(ev) = TrayIconEvent::receiver().try_recv() {
                match ev {
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                    | TrayIconEvent::DoubleClick { .. } => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    }
                    _ => {}
                }
            }
            while let Ok(ev) = MenuEvent::receiver().try_recv() {
                match ev.id.0.as_str() {
                    "play" => self.toggle_pause(),
                    "stop" => {
                        self.stop_player();
                        self.status = "Остановлено".to_string();
                    }
                    "show" => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    }
                    "quit" => {
                        self.quitting = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    _ => {}
                }
            }
        }
        // Закрытие окна = спрятать в трей (музыка продолжает играть); выход — из меню трея.
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        self.poll_meta(false);

        // Автопереподключение, если поток оборвался.
        if self.state == PlayState::Playing && self.last_restart.elapsed() > Duration::from_secs(5) {
            let ended = self.player.as_ref().map(|p| p.sink.empty()).unwrap_or(false);
            if ended {
                if let Some(p) = &self.player {
                    if let Some(e) = p.shared.error() {
                        self.error = Some(e);
                    }
                }
                self.last_restart = Instant::now();
                self.start_playback();
            }
        }

        if self.expanded {
            self.render_expanded(ctx);
            self.update_tray_texts();
            ctx.request_repaint_after(Duration::from_millis(300));
            return;
        }

        // Верхняя панель: логотип, поиск, регион, развёрнутый вид.
        egui::TopBottomPanel::top("topbar")
            .frame(
                egui::Frame::none()
                    .fill(egui::Color32::BLACK)
                    .inner_margin(egui::Margin::symmetric(14.0, 10.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    egui::Frame::none()
                        .fill(egui::Color32::from_rgb(255, 233, 0))
                        .rounding(egui::Rounding::same(8.0))
                        .inner_margin(egui::Margin::symmetric(9.0, 5.0))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new("♪")
                                    .color(egui::Color32::BLACK)
                                    .strong()
                                    .size(16.0),
                            );
                        });
                    ui.label(bold_text("Яндекс Радио", 20.0));
                    ui.add_space(18.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.search)
                            .hint_text("Поиск станций и городов…")
                            .desired_width(380.0),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let rname = self.region_name_for(&self.region_pref.clone());
                        let auto_tag = if !self.manual_region
                            && self.auto_region.as_deref() == Some(self.region_pref.as_str())
                        {
                            " (авто)"
                        } else {
                            ""
                        };
                        let region_btn = if self.regions_open {
                            format!("Регион: {rname}{auto_tag} ▴")
                        } else {
                            format!("Регион: {rname}{auto_tag} ▾")
                        };
                        if ui.button(region_btn).clicked() {
                            self.regions_open = !self.regions_open;
                        }
                        if self.selected.is_some() && ui.button("Во весь экран").clicked() {
                            self.expanded = true;
                        }
                    });
                });
                gradient_strip(ui);
            });

        // Сворачивающаяся панель регионов.
        if self.regions_open && self.tab != Tab::Settings {
            let regions_snapshot = self.regions.clone();
            let mut chosen_region: Option<String> = None;
            egui::TopBottomPanel::top("regions")
                .frame(
                    egui::Frame::none()
                        .fill(egui::Color32::from_rgb(18, 18, 18))
                        .inner_margin(egui::Margin::same(14.0)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.region_search)
                                .hint_text("Поиск региона")
                                .desired_width(200.0),
                        );
                        if self.catalog_loading {
                            let frac = if self.catalog_regions_total > 0 {
                                self.catalog_regions_done as f32 / self.catalog_regions_total as f32
                            } else {
                                0.0
                            };
                            ui.add(egui::ProgressBar::new(frac).text(format!(
                                "Каталог: {}/{} регионов",
                                self.catalog_regions_done, self.catalog_regions_total
                            )));
                        } else {
                            ui.label(format!("В каталоге: {} станций", self.catalog.len()));
                        }
                    });
                    let needle = self.region_search.to_lowercase();
                    egui::ScrollArea::vertical().max_height(150.0).show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .selectable_label(self.region_filter == "all", "Все регионы")
                                .clicked()
                            {
                                chosen_region = Some("all".to_string());
                            }
                            for (slug, name) in &regions_snapshot {
                                if !needle.is_empty() && !name.to_lowercase().contains(&needle) {
                                    continue;
                                }
                                if ui
                                    .selectable_label(self.region_filter == *slug, name.as_str())
                                    .clicked()
                                {
                                    chosen_region = Some(slug.clone());
                                }
                            }
                        });
                    });
                });
            if let Some(slug) = chosen_region {
                if slug == "all" {
                    self.region_filter = slug;
                } else {
                    self.region_filter = slug.clone();
                    self.region_pref = slug;
                    self.manual_region = true;
                }
            }
        }

        // Сайдбар: навигация, недавние, жанры, быстрые регионы.
        egui::SidePanel::left("sidebar")
            .default_width(248.0)
            .frame(
                egui::Frame::none()
                    .fill(egui::Color32::BLACK)
                    .inner_margin(egui::Margin::same(12.0)),
            )
            .show(ctx, |ui| {
                if nav_row(ui, "Главная", self.tab == Tab::Radio).clicked() {
                    self.tab = Tab::Radio;
                }
                if nav_row(ui, "Избранное", self.tab == Tab::Favorites).clicked() {
                    self.tab = Tab::Favorites;
                }
                if nav_row(ui, "Настройки", self.tab == Tab::Settings).clicked() {
                    self.tab = Tab::Settings;
                }
                ui.separator();
                ui.add_space(4.0);

                let recent_slugs = self.settings.recent.clone();
                if !recent_slugs.is_empty() && self.tab == Tab::Radio {
                    ui.label(
                        egui::RichText::new("НЕДАВНО СЛУШАЛИ")
                            .small()
                            .color(egui::Color32::from_rgb(130, 134, 144)),
                    );
                    for slug in recent_slugs.iter().take(6) {
                        let Some(entry) = self.catalog.iter().find(|e| &e.slug == slug).cloned() else {
                            continue;
                        };
                        let key = format!("logo:{}", entry.slug);
                        let frame_resp = egui::Frame::none()
                            .inner_margin(egui::Margin::symmetric(6.0, 4.0))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    if !self.textures.contains_key(&key) {
                                        self.spawn_logo(key.clone(), entry.logo.clone());
                                    }
                                    self.tex_image(ui, &key, 32.0);
                                    ui.vertical(|ui| {
                                        ui.add(egui::Label::new(bold_text(&entry.name, 14.0)).truncate());
                                        ui.label(
                                            egui::RichText::new(entry.compact_name.as_str())
                                                .small()
                                                .color(egui::Color32::from_rgb(150, 154, 162)),
                                        );
                                    });
                                });
                            });
                        let row_click = ui.interact(
                            frame_resp.response.rect,
                            ui.id().with(format!("recent-{}", entry.slug)),
                            egui::Sense::click(),
                        );
                        if row_click.clicked() {
                            let s = entry.slug.clone();
                            self.select_variant(&s, true);
                        }
                    }
                    ui.separator();
                }

                ui.label(
                    egui::RichText::new("ЖАНРЫ")
                        .small()
                        .color(egui::Color32::from_rgb(130, 134, 144)),
                );
                let genres_snapshot = self.genres_list.clone();
                egui::ScrollArea::vertical()
                    .max_height(190.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        if nav_row(ui, "Все жанры", self.genre_filter.is_empty()).clicked() {
                            self.genre_filter.clear();
                        }
                        for (slug, name) in &genres_snapshot {
                            if nav_row(ui, name.as_str(), self.genre_filter == *slug).clicked() {
                                self.genre_filter = slug.clone();
                            }
                        }
                    });
                ui.separator();
                ui.label(
                    egui::RichText::new("РЕГИОНЫ")
                        .small()
                        .color(egui::Color32::from_rgb(130, 134, 144)),
                );
                for (slug, name) in [
                    ("all", "Все регионы"),
                    ("russia", "Россия"),
                    ("moscow", "Москва"),
                    ("saint-petersburg", "Санкт-Петербург"),
                ] {
                    if nav_row(ui, name, self.region_filter == slug).clicked() {
                        self.region_filter = slug.to_string();
                        if slug != "all" {
                            self.region_pref = slug.to_string();
                            self.manual_region = true;
                        }
                    }
                }
                if nav_row(ui, "Все города…", self.regions_open).clicked() {
                    self.regions_open = !self.regions_open;
                }
                let spare = (ui.available_height() - 64.0).max(0.0);
                ui.allocate_space(egui::vec2(0.0, spare));
                if self.catalog_loading {
                    let frac = if self.catalog_regions_total > 0 {
                        self.catalog_regions_done as f32 / self.catalog_regions_total as f32
                    } else {
                        0.0
                    };
                    ui.add(egui::ProgressBar::new(frac).text(format!(
                        "Каталог: {}/{} регионов",
                        self.catalog_regions_done, self.catalog_regions_total
                    )));
                } else {
                    ui.label(
                        egui::RichText::new(format!("Станций: {}", self.catalog.len()))
                            .small()
                            .color(egui::Color32::from_rgb(120, 124, 132)),
                    );
                }
                ui.label(
                    egui::RichText::new("YamRadio 0.5.1")
                        .small()
                        .color(egui::Color32::from_rgb(90, 94, 102)),
                );
            });

        // Нижний плеер-бар (как в официальном приложении).
        egui::TopBottomPanel::bottom("playerbar")
            .frame(
                egui::Frame::none()
                    .fill(egui::Color32::from_rgb(20, 20, 20))
                    .inner_margin(egui::Margin::same(12.0)),
            )
            .show(ctx, |ui| {
                self.bottom_bar_ui(ui);
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(egui::Color32::from_rgb(18, 18, 18)))
            .show(ctx, |ui| {
                match self.tab {
                    Tab::Settings => {
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            self.settings_ui(ui);
                        });
                    }
                    Tab::Favorites => {
                        ui.horizontal(|ui| {
                            ui.label(bold_text("Избранное", 24.0));
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} станций",
                                    self.brands.iter().filter(|b| self.is_favorite_brand(b)).count()
                                ))
                                .color(egui::Color32::from_rgb(150, 154, 162)),
                            );
                        });
                        ui.add_space(8.0);
                        let filtered = self.filtered_brands();
                        self.grid_ui(ui, &filtered);
                    }
                    Tab::Radio => {
                        let filtered = self.filtered_brands();
                        ui.horizontal(|ui| {
                            let title = if !self.search.trim().is_empty() {
                                "Результаты поиска".to_string()
                            } else if !self.genre_filter.is_empty() {
                                self.genre_name(&self.genre_filter.clone())
                            } else {
                                "Все станции".to_string()
                            };
                            ui.label(bold_text(&title, 24.0));
                            ui.label(
                                egui::RichText::new(format!("{} станций", filtered.len()))
                                    .color(egui::Color32::from_rgb(150, 154, 162)),
                            );
                            if self.catalog_loading {
                                ui.label("загрузка каталога…");
                            }
                        });
                        ui.add_space(8.0);
                        self.grid_ui(ui, &filtered);
                    }
                }
            });

        self.update_tray_texts();
        ctx.request_repaint_after(Duration::from_millis(300));
    }
}

fn cli_check() -> i32 {
    let client = match http_client() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ошибка: {e}");
            return 1;
        }
    };
    match fetch_stations(&client, DEFAULT_REGION) {
        Ok(stations) => println!("станций (федеральный список): {}", stations.len()),
        Err(e) => {
            eprintln!("ошибка списка станций: {e}");
            return 1;
        }
    }
    match fetch_stream_url(&client, "europa-plus", "russia") {
        Ok(url) => {
            println!("поток europa-plus/russia: {url}");
            match http_text(&client, &url) {
                Ok(master) => {
                    let variants = parse_master_playlist(&master);
                    match pick_variant(&variants) {
                        Some(v) => println!("вариант: {} kbps {}", v.bandwidth / 1000, v.codecs),
                        None => {
                            eprintln!("нет вариантов в мастер-плейлисте");
                            return 1;
                        }
                    }
                }
                Err(e) => {
                    eprintln!("ошибка плейлиста: {e}");
                    return 1;
                }
            }
        }
        Err(e) => {
            eprintln!("ошибка ссылки на поток: {e}");
            return 1;
        }
    }
    if let Some(m) = fetch_recently_played(&client, "europa-plus", "russia") {
        println!("сейчас играет: {} — {}", m.artist, m.title);
    }
    0
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--check" || a == "-h" || a == "--help") {
        if args.iter().any(|a| a == "-h" || a == "--help") {
            println!("YamRadio — Яндекс Радио (GUI). Без аргументов запускается графический плеер.\n  --check   консольная проверка API и потока без звука");
            std::process::exit(0);
        }
        std::process::exit(cli_check());
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 720.0])
            .with_min_inner_size([760.0, 480.0])
            .with_title("Яндекс Радио"),
        ..Default::default()
    };
    if let Err(e) = eframe::run_native(
        "Яндекс Радио",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    ) {
        eprintln!("ошибка GUI: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests_v3 {
    use super::*;

    fn entry(slug: &str, region: &str) -> CatalogEntry {
        CatalogEntry {
            slug: slug.to_string(),
            station_slug: "brand".to_string(),
            station_name: "Brand".to_string(),
            short_slug: "russia".to_string(),
            name: "Brand".to_string(),
            compact_name: "City".to_string(),
            logo: "https://x/200x200".to_string(),
            theme_color: "#FF0000".to_string(),
            frequency: String::new(),
            region_slug: region.to_string(),
            region_name: region.to_string(),
            genres: vec!["pop".to_string()],
            listeners: 0,
        }
    }

    #[test]
    fn dedup_prefers_russia() {
        let out = dedup_catalog(vec![entry("a-russia", "moscow"), entry("a-russia", "russia"), entry("b-x", "moscow")]);
        assert_eq!(out.len(), 2);
        let a = out.iter().find(|e| e.slug == "a-russia").unwrap();
        assert_eq!(a.region_slug, "russia");
    }

    #[test]
    fn quality_pick() {
        let vs = vec![
            Variant { bandwidth: 116400, codecs: "mp4a.40.2".into(), url: "hi".into() },
            Variant { bandwidth: 68400, codecs: "mp4a.40.5".into(), url: "mid".into() },
            Variant { bandwidth: 36400, codecs: "mp4a.40.29".into(), url: "low".into() },
        ];
        assert_eq!(pick_variant_quality(&vs, "high").unwrap().url, "hi");
        assert_eq!(pick_variant_quality(&vs, "mid").unwrap().url, "mid");
        assert_eq!(pick_variant_quality(&vs, "low").unwrap().url, "low");
        assert_eq!(pick_variant_quality(&vs, "auto").unwrap().url, "hi");
    }

    #[test]
    fn settings_roundtrip() {
        let mut s = Settings::default();
        s.volume = 0.42;
        s.quality = "mid".into();
        s.favorites = vec!["a-russia".into()];
        let text = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&text).unwrap();
        assert_eq!(back.volume, 0.42);
        assert_eq!(back.quality, "mid");
        assert_eq!(back.favorites, vec!["a-russia".to_string()]);
    }

    #[test]
    fn segment_payload_strips_id3() {
        let mut d = TsDemuxer::default();
        // ID3v2: "ID3" + ver(2) + flags(0) + syncsafe size=5, затем 5 байт тега и ADTS-байты.
        let mut seg = vec![b'I', b'D', b'3', 0x04, 0x00, 0x00, 0, 0, 0, 5];
        seg.extend_from_slice(b"12345");
        seg.extend_from_slice(&[0xFF, 0xF1, 0x50, 0x80]);
        assert_eq!(segment_payload(&seg, &mut d), vec![0xFF, 0xF1, 0x50, 0x80]);
    }

    #[test]
    fn segment_payload_raw_aac_passthrough() {
        let mut d = TsDemuxer::default();
        let raw = vec![0xFF, 0xF1, 0x50, 0x80, 1, 2, 3];
        assert_eq!(segment_payload(&raw, &mut d), raw);
    }

    #[test]
    fn pct_encode_path() {
        assert_eq!(pct_encode("kasimov-ryazanskaya oblast'"), "kasimov-ryazanskaya%20oblast%27");
        assert!(!pct_encode("аbatskij").contains('а'));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts_packet(pid: u16, pusi: bool, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0u8; 188];
        p[0] = 0x47;
        p[1] = ((pid >> 8) as u8 & 0x1F) | if pusi { 0x40 } else { 0 };
        p[2] = (pid & 0xFF) as u8;
        p[3] = 0x10; // payload only
        p[4..4 + payload.len()].copy_from_slice(payload);
        p
    }

    fn pat_packet(pmt_pid: u16) -> Vec<u8> {
        // pointer(0) + table_id(0) + sec_len(9+4=13 -> 0xB0 0x0D) + tsid + ver + sec + last + entry + crc(4 zero)
        let mut pl = vec![0u8, 0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00];
        pl.push(0x00); // program 1 (high byte)
        pl.push(0x01); // program 1 (low)
        pl.push(0xF0 | ((pmt_pid >> 8) as u8 & 0x1F));
        pl.push((pmt_pid & 0xFF) as u8);
        pl.extend_from_slice(&[0, 0, 0, 0]); // CRC-заглушка
        ts_packet(0, true, &pl)
    }

    fn pmt_packet(pmt_pid: u16, audio_pid: u16) -> Vec<u8> {
        // pointer(0) + table_id(2) + sec_len + ... короткий PMT с одним AAC-стримом
        let mut pl = vec![0u8, 0x02];
        let body: Vec<u8> = vec![
            0xB0, 0x17, // section_length = 23 (без CRC учтён приблизительно)
            0x00, 0x01, // tsid
            0xC1, 0x00, 0x00, // версия/секции
            0xE0 | ((audio_pid >> 8) as u8 & 0x1F), (audio_pid & 0xFF) as u8, // PCR PID (совпадёт с audio)
            0xF0, 0x00, // program_info_length = 0
            0x0F, // stream_type AAC ADTS
            0xE0 | ((audio_pid >> 8) as u8 & 0x1F), (audio_pid & 0xFF) as u8, // elementary PID
            0xF0, 0x00, // ES_info_length = 0
        ];
        pl.extend_from_slice(&body);
        pl.extend_from_slice(&[0, 0, 0, 0]); // CRC
        ts_packet(pmt_pid, true, &pl)
    }

    fn pes_packet(audio_pid: u16, pusi: bool, payload: &[u8], total_data_len: usize) -> Vec<u8> {
        let mut pl = Vec::new();
        if pusi {
            // PES_packet_length = 3 служебных байта после поля длины + все данные PES.
            let pes_len = (3 + total_data_len) as u16;
            pl.extend_from_slice(&[
                0, 0, 1, 0xC0, (pes_len >> 8) as u8, (pes_len & 0xFF) as u8, 0x80, 0x00, 0x00,
            ]);
        }
        pl.extend_from_slice(payload);
        ts_packet(audio_pid, pusi, &pl)
    }

    #[test]
    fn ts_demux_extracts_adts_payload() {
        let mut d = TsDemuxer::default();
        let mut stream = Vec::new();
        stream.extend(pat_packet(0x1000));
        stream.extend(pmt_packet(0x1000, 0x101));
        // Первый TS-пакет PES заполнен данными целиком (175 байт после заголовка),
        // остаток PES — в следующем пакете без PUSI.
        let first = vec![b'A'; 175];
        stream.extend(pes_packet(0x101, true, &first, 178));
        stream.extend(pes_packet(0x101, false, b"END", 0));
        let out = d.feed(&stream);
        let mut expected = vec![b'A'; 175];
        expected.extend_from_slice(b"END");
        assert_eq!(out, expected);
    }

    #[test]
    fn ts_demux_survives_split_packets() {
        let mut d = TsDemuxer::default();
        let mut stream = Vec::new();
        stream.extend(pat_packet(0x1000));
        stream.extend(pmt_packet(0x1000, 0x101));
        stream.extend(pes_packet(0x101, true, b"ABCDEF", 6));
        let half = stream.len() / 2;
        let mut out = d.feed(&stream[..half]);
        out.extend(d.feed(&stream[half..]));
        assert_eq!(out, b"ABCDEF".to_vec());
    }

    #[test]
    fn master_playlist_picks_aac_lc() {
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=116400,CODECS=\"mp4a.40.2\"\n112/playlist.m3u8?hlssid=x\n#EXT-X-STREAM-INF:BANDWIDTH=68400,CODECS=\"mp4a.40.5\"\n64/playlist.m3u8?hlssid=x\n";
        let vs = parse_master_playlist(text);
        assert_eq!(vs.len(), 2);
        assert_eq!(pick_variant(&vs).unwrap().bandwidth, 116400);
    }

    #[test]
    fn media_playlist_sequences() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:42\n#EXTINF:6.0,\na.ts\n#EXTINF:6.0,\nb.ts\n";
        let pl = parse_media_playlist(text);
        assert_eq!(pl.media_seq, 42);
        assert_eq!(pl.segments, vec![(42, "a.ts".to_string()), (43, "b.ts".to_string())]);
    }

    #[test]
    fn resolve_relative() {
        assert_eq!(
            resolve_url("https://h.example/11/playlist.m3u8", "112/playlist.m3u8?x=1"),
            "https://h.example/11/112/playlist.m3u8?x=1"
        );
        assert_eq!(resolve_url("https://h.example/a/b.m3u8", "/seg.ts"), "https://h.example/seg.ts");
    }

    #[test]
    fn sized_image_templates() {
        assert_eq!(
            sized_image("avatars.yandex.net/get-music-content/1/2/%%", "200x200"),
            "https://avatars.yandex.net/get-music-content/1/2/200x200"
        );
    }
}
