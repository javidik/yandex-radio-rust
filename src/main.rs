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
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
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
fn fetch_station_detail(client: &Client, slug: &str, region: &str) -> Res<(Vec<StreamItem>, Option<String>)> {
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
    Ok((streams, default_short))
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

fn hls_worker(client: Client, master_url: String, shared: Arc<Shared>, stop: Arc<AtomicBool>) {
    let run = |client: &Client, shared: &Shared, stop: &AtomicBool| -> Res<()> {
        let master_text = http_text(client, &master_url)?;
        let variants = parse_master_playlist(&master_text);
        let variant = pick_variant(&variants).ok_or("в мастер-плейлисте нет вариантов аудио")?;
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
                        let adts = demuxer.feed(&bytes);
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
        .build()
        .ok()?;
    Some(TrayParts { icon: tray, play_item, title_item })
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
    Stations(Vec<StationItem>),
    Streams { station: String, streams: Vec<StreamItem>, default_short: Option<String> },
    PlayerReady(Box<PlayerParts>),
    PlayerErr(String),
    Meta(Option<TrackMeta>),
    Bytes { key: String, bytes: Vec<u8> },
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
    region_slug: String,
    stations: Vec<StationItem>,
    search: String,
    selected_station: Option<usize>,
    streams: Vec<StreamItem>,
    selected_stream: Option<usize>,
    streams_for: String,
    state: PlayState,
    player: Option<PlayerParts>,
    pending_station: String,
    pending_stream: String,
    volume: f32,
    now: Option<TrackMeta>,
    textures: HashMap<String, egui::TextureHandle>,
    logo_requested: std::collections::HashSet<String>,
    tray: Option<TrayParts>,
    quitting: bool,
    tray_text: String,
    status: String,
    error: Option<String>,
    last_meta_poll: Instant,
    last_restart: Instant,
    listen_base: Duration,
    listen_started: Option<Instant>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // Шрифт с кириллицей (Noto Sans) — дефолтные шрифты egui её не покрывают.
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "noto".to_string(),
            egui::FontData::from_static(include_bytes!("../assets/fonts/NotoSans-Regular.ttf")).into(),
        );
        if let Some(fam) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            fam.insert(0, "noto".to_string());
        }
        cc.egui_ctx.set_fonts(fonts);
        cc.egui_ctx.set_visuals(egui::Visuals::dark());

        let client = http_client().expect("http client");
        let (tx, rx) = mpsc::channel::<Msg>();
        let output = rodio::OutputStream::try_default().ok();
        let mut app = Self {
            client,
            tx,
            rx,
            output,
            regions: Vec::new(),
            region_slug: DEFAULT_REGION.to_string(),
            stations: Vec::new(),
            search: String::new(),
            selected_station: None,
            streams: Vec::new(),
            selected_stream: None,
            streams_for: String::new(),
            state: PlayState::Idle,
            player: None,
            pending_station: String::new(),
            pending_stream: String::new(),
            volume: 0.8,
            now: None,
            textures: HashMap::new(),
            logo_requested: std::collections::HashSet::new(),
            tray: create_tray(),
            quitting: false,
            tray_text: String::new(),
            status: "Загрузка списка станций…".to_string(),
            error: None,
            last_meta_poll: Instant::now() - Duration::from_secs(60),
            last_restart: Instant::now(),
            listen_base: Duration::ZERO,
            listen_started: None,
        };
        if app.output.is_none() {
            app.error = Some("Нет звукового устройства".to_string());
        }
        let tx2 = app.tx.clone();
        let client2 = app.client.clone();
        std::thread::spawn(move || {
            let _ = tx2.send(Msg::Regions(fetch_regions(&client2).unwrap_or_default()));
        });
        app
    }

    fn region_name(&self) -> String {
        if self.region_slug == DEFAULT_REGION {
            return "Россия".to_string();
        }
        self.regions
            .iter()
            .find(|(s, _)| *s == self.region_slug)
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| self.region_slug.clone())
    }

    fn spawn_stations(&self) {
        let tx = self.tx.clone();
        let client = self.client.clone();
        let region = self.region_slug.clone();
        std::thread::spawn(move || {
            let _ = tx.send(match fetch_stations(&client, &region) {
                Ok(st) => Msg::Stations(st),
                Err(_) => Msg::Stations(Vec::new()),
            });
        });
    }

    fn select_station(&mut self, idx: usize) {
        if self.selected_station == Some(idx) {
            return;
        }
        self.selected_station = Some(idx);
        self.streams.clear();
        self.selected_stream = None;
        self.streams_for = self.stations[idx].slug.clone();
        let slug0 = self.stations[idx].slug.clone();
        self.spawn_logo(format!("logo:{slug0}"), self.stations[idx].logo_url.clone());
        self.spawn_logo(format!("logobig:{slug0}"), self.stations[idx].logo_big_url.clone());
        let tx = self.tx.clone();
        let client = self.client.clone();
        let slug = self.stations[idx].slug.clone();
        let region = self.region_slug.clone();
        std::thread::spawn(move || {
            let (streams, default_short) =
                fetch_station_detail(&client, &slug, &region).unwrap_or_default();
            let _ = tx.send(Msg::Streams { station: slug, streams, default_short });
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

    fn current_slugs(&self) -> Option<(String, String)> {
        let si = self.selected_station?;
        let ti = self.selected_stream?;
        Some((self.stations[si].slug.clone(), self.streams[ti].slug.clone()))
    }

    fn start_playback(&mut self) {
        let Some((station, stream)) = self.current_slugs() else {
            return;
        };
        if self.output.is_none() {
            self.error = Some("Нет звукового устройства".to_string());
            return;
        }
        self.stop_player();
        self.state = PlayState::Loading;
        self.error = None;
        self.status = "Подключение к потоку…".to_string();
        self.pending_station = station.clone();
        self.pending_stream = stream.clone();
        let tx = self.tx.clone();
        let client = self.client.clone();
        let volume = self.volume;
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
                std::thread::spawn(move || hls_worker(client2, url, shared2, stop2))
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
        let (station, stream) = if self.state == PlayState::Loading || self.player.is_some() {
            (self.pending_station.clone(), self.pending_stream.clone())
        } else {
            match self.current_slugs() {
                Some(v) => v,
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
                self.spawn_stations();
            }
            Msg::Stations(stations) => {
                self.stations = stations;
                self.status = format!("Станций: {}", self.stations.len());
                let idx = self
                    .stations
                    .iter()
                    .position(|s| s.slug == "europa-plus")
                    .or(if self.stations.is_empty() { None } else { Some(0) });
                if let Some(i) = idx {
                    self.select_station(i);
                }
            }
            Msg::Streams { station, streams, default_short } => {
                if self.streams_for == station {
                    self.streams = streams;
                    self.selected_stream = default_short
                        .as_ref()
                        .and_then(|d| self.streams.iter().position(|s| &s.short_slug == d))
                        .or_else(|| self.streams.iter().position(|s| s.short_slug == "russia"))
                        .or_else(|| self.streams.iter().position(|s| s.slug.ends_with("-russia")))
                        .or(if self.streams.is_empty() { None } else { Some(0) });
                }
            }
            Msg::PlayerReady(parts) => {
                if self.state != PlayState::Loading {
                    // «Стоп» нажали, пока поток подключался: гасим воркер и выходим.
                    parts.stop.store(true, Ordering::Relaxed);
                    parts.shared.stop_with(None);
                    return;
                }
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
                    let changed = self.now.as_ref().map(|n| n.track_id.clone()) != Some(m.track_id.clone());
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
                    if self.textures.len() > 24 {
                        self.textures.clear();
                    }
                    self.textures.insert(key, tex);
                }
            }
        }
    }

    fn update_tray_texts(&mut self) {
        let Some(tray) = &self.tray else {
            return;
        };
        let station_name = self
            .selected_station
            .and_then(|i| self.stations.get(i))
            .map(|s| s.name.clone())
            .unwrap_or_default();
        let title_text = match &self.now {
            Some(m) => format!("♪ {} – {}", m.artist, m.title),
            None if station_name.is_empty() => "Яндекс Радио".to_string(),
            None => station_name.clone(),
        };
        let tip = if station_name.is_empty() {
            title_text.clone()
        } else if let Some(m) = &self.now {
            format!("{station_name} — {} – {}", m.artist, m.title)
        } else {
            station_name.clone()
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

    fn tex_image(&self, ui: &mut egui::Ui, key: &str, size: f32) {
        if let Some(tex) = self.textures.get(key) {
            let img = egui::Image::new(egui::load::SizedTexture::new(tex.id(), tex.size_vec2()))
                .fit_to_exact_size(egui::vec2(size, size));
            ui.add(img);
        } else {
            ui.label("♪");
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(msg) = self.rx.try_recv() {
            self.handle_msg(ctx, msg);
        }
        // События трея: клик/даблклик показывает окно, меню управляет плеером.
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
            if let Ok(ev) = MenuEvent::receiver().try_recv() {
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

        let regions_snapshot = self.regions.clone();
        let mut new_region: Option<String> = None;
        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Яндекс Радио");
                let current = self.region_name();
                egui::ComboBox::from_label("Регион")
                    .selected_text(current)
                    .show_ui(ui, |ui| {
                        let mut tmp = self.region_slug.clone();
                        for (slug, name) in &regions_snapshot {
                            if ui.selectable_value(&mut tmp, slug.clone(), name.as_str()).changed()
                                && tmp != self.region_slug
                            {
                                new_region = Some(tmp.clone());
                            }
                        }
                    });
                ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("Поиск станции").desired_width(220.0));
            });
        });
        if let Some(region) = new_region {
            self.region_slug = region;
            self.stop_player();
            self.selected_station = None;
            self.stations.clear();
            self.streams.clear();
            self.status = "Загрузка списка станций…".to_string();
            self.spawn_stations();
        }

        egui::SidePanel::left("stations").default_width(230.0).show(ctx, |ui| {
            ui.heading("Станции");
            ui.separator();
            if self.stations.is_empty() {
                ui.label("Загрузка…");
            }
            let needle = self.search.to_lowercase();
            let filtered: Vec<usize> = self
                .stations
                .iter()
                .enumerate()
                .filter(|(_, s)| needle.is_empty() || s.name.to_lowercase().contains(&needle))
                .map(|(i, _)| i)
                .collect();
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                for i in filtered {
                    let sel = self.selected_station == Some(i);
                    let key = format!("logo:{}", self.stations[i].slug);
                    if !self.textures.contains_key(&key) {
                        let url = self.stations[i].logo_url.clone();
                        self.spawn_logo(key.clone(), url);
                    }
                    ui.horizontal(|ui| {
                        self.tex_image(ui, &key, 28.0);
                        if ui.selectable_label(sel, self.stations[i].name.as_str()).clicked() {
                            self.select_station(i);
                        }
                    });
                }
            });
        });

        egui::TopBottomPanel::bottom("footer").show(ctx, |ui| {
            ui.small("radio.yandex.ru • публичное API без авторизации • неофициальный клиент на Rust/egui");
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            let Some(si) = self.selected_station else {
                ui.label("Выберите станцию слева.");
                return;
            };
            let station = self.stations[si].clone();
            ui.horizontal(|ui| {
                self.tex_image(ui, &format!("logobig:{}", station.slug), 120.0);
                ui.vertical(|ui| {
                    ui.heading(station.name.as_str());
                    if self.streams.is_empty() {
                        ui.label("Загрузка потоков (регионов)…");
                    }
                });
            });
            if !self.streams.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Регион вещания:");
                    let streams_snapshot: Vec<StreamItem> = self.streams.clone();
                    let mut clicked_stream: Option<usize> = None;
                    for (i, s) in streams_snapshot.iter().enumerate() {
                        let sel = self.selected_stream == Some(i);
                        let label = if s.compact_name.is_empty() { s.name.clone() } else { s.compact_name.clone() };
                        if ui.selectable_label(sel, label).clicked() {
                            clicked_stream = Some(i);
                        }
                    }
                    if let Some(i) = clicked_stream {
                        self.selected_stream = Some(i);
                        if self.player.is_some() || self.state == PlayState::Loading {
                            self.start_playback();
                        }
                    }
                });
            }

            ui.add_space(10.0);
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    match &self.now {
                        Some(m) => {
                            self.tex_image(ui, &format!("meta:{}", m.track_id), 96.0);
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new("● LIVE").color(egui::Color32::RED).strong());
                                    ui.label(format!("в эфире {}", fmt_clock(self.listen_elapsed())));
                                });
                                ui.label("Сейчас играет:");
                                ui.heading(m.title.as_str());
                                ui.label(m.artist.as_str());
                            });
                        }
                        None => {
                            ui.label("♪");
                            ui.label("Нажмите «Играть» — здесь появится текущий трек.");
                        }
                    }
                });
            });

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let play_label = match self.state {
                    PlayState::Playing => "❚❚ Пауза",
                    PlayState::Loading => "Подключение…",
                    _ => "▶ Играть",
                };
                if ui.button(play_label).clicked() && self.state != PlayState::Loading {
                    self.toggle_pause();
                }
                if ui.button("■ Стоп").clicked() {
                    self.stop_player();
                    self.status = "Остановлено".to_string();
                }
                ui.add(egui::Slider::new(&mut self.volume, 0.0..=1.0).text("Громкость"));
                if let Some(p) = &self.player {
                    p.sink.set_volume(self.volume);
                }
            });
            if let Some(e) = &self.error {
                ui.label(egui::RichText::new(e).color(egui::Color32::LIGHT_RED));
            } else if self.state == PlayState::Loading || self.state == PlayState::Playing || self.state == PlayState::Paused {
                ui.label(self.status.as_str());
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
        Ok(stations) => println!("станций: {}", stations.len()),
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
            .with_inner_size([780.0, 540.0])
            .with_min_inner_size([600.0, 440.0])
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
