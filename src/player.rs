//! Seekable HTTP-Range MP4 (H.264 + AAC `itag 18`) streaming player for VioletOS.
//! - Uses 1 persistent TLS keep-alive socket with a 256 KiB read-ahead cache + cached `moov` header
//! - True `av_seek_frame` keyframe seeking anywhere in 0%..100% of any video (even 3-hour movies!)
//! - Generation-tagged audio queue flushes stale PCM instantly on seek/pause
//! - Adaptive decode threads (1 on 1-core Moto G Play 2024, up to 4 on SMP/QEMU)
//! - Never silently resets to 0:00 on error!
use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use violet::{Canvas, Rect};

use crate::net::{self, KeepAliveClient};
use crate::youtube::{self, StreamKind, VideoItem};

const AVSEEK_SIZE: libc::c_int = 0x10000;
const AVERROR_EOF: libc::c_int = -(('E' as i32) | (('O' as i32) << 8) | (('F' as i32) << 16) | ((' ' as i32) << 24));
const READ_CHUNK: u64 = 256 * 1024; // 256 KiB read-ahead per HTTP Range request
const HEADER_CACHE_CAP: u64 = 512 * 1024; // Keep first 512 KiB (ftyp + moov) cached forever

type IoReadFn = extern "C" fn(*mut libc::c_void, *mut u8, libc::c_int) -> libc::c_int;
type IoSeekFn = extern "C" fn(*mut libc::c_void, i64, libc::c_int) -> i64;

#[repr(C)]
struct FfStream {
    _priv: [u8; 0],
}

extern "C" {
    fn ff_init_once();
    fn ff_open_stream(
        opaque: *mut libc::c_void,
        read_fn: IoReadFn,
        seek_fn: Option<IoSeekFn>,
        max_w: libc::c_int,
        max_h: libc::c_int,
        threads: libc::c_int,
    ) -> *mut FfStream;
    fn ff_duration_ms(s: *mut FfStream) -> i64;
    fn ff_video_width(s: *mut FfStream) -> libc::c_int;
    fn ff_video_height(s: *mut FfStream) -> libc::c_int;
    fn ff_seek_ms(s: *mut FfStream, target_ms: i64) -> libc::c_int;
    fn ff_set_skip_nonref(s: *mut FfStream, enable: libc::c_int);
    fn ff_next_ex(
        s: *mut FfStream,
        out_ptr: *mut *const u8,
        out_len: *mut libc::c_int,
        out_w: *mut libc::c_int,
        out_h: *mut libc::c_int,
        out_pts_ms: *mut i64,
        skip_video_convert: libc::c_int,
        audio_only: libc::c_int,
    ) -> libc::c_int;
    fn ff_close(s: *mut FfStream);
}

#[derive(Clone)]
pub struct VideoFrame {
    pub w: usize,
    pub h: usize,
    pub px: Arc<Vec<u32>>,
}

pub struct PlayerSnapshot {
    pub video_id: String,
    pub title: String,
    pub author: String,
    pub views: String,
    pub status: String,
    pub error: Option<String>,
    pub quality_label: String,
    pub audio_only: bool,
    pub is_live: bool,
    pub codec_info: String,
    pub frame: Option<VideoFrame>,
    pub frame_seq: u64,
    pub fps_x10: u32,
}

pub struct VideoPlayer {
    pub state: Arc<Mutex<PlayerSnapshot>>,
    pub paused: Arc<AtomicBool>,
    pub audio_only: Arc<AtomicBool>,
    pub position_ms: Arc<AtomicU32>,
    pub duration_ms: Arc<AtomicU32>,
    pub buffered_ms: Arc<AtomicU32>,
    seek_target_ms: Arc<AtomicI64>,
    audio_gen: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
}

impl VideoPlayer {
    pub fn start(item: VideoItem) -> Self {
        unsafe { ff_init_once() };
        let state = Arc::new(Mutex::new(PlayerSnapshot {
            video_id: item.id.clone(),
            title: item.title.clone(),
            author: item.channel.clone(),
            views: item.views.clone(),
            status: "Connecting to YouTube…".into(),
            error: None,
            quality_label: "360p".into(),
            audio_only: false,
            is_live: false,
            codec_info: "360p H.264 · AAC".into(),
            frame: None,
            frame_seq: 0,
            fps_x10: 0,
        }));
        let paused = Arc::new(AtomicBool::new(false));
        let audio_only = Arc::new(AtomicBool::new(false));
        let position_ms = Arc::new(AtomicU32::new(0));
        let duration_ms = Arc::new(AtomicU32::new(0));
        let buffered_ms = Arc::new(AtomicU32::new(0));
        let seek_target_ms = Arc::new(AtomicI64::new(-1));
        let audio_gen = Arc::new(AtomicU32::new(1));
        let stop = Arc::new(AtomicBool::new(false));

        let p = Self {
            state: state.clone(),
            paused: paused.clone(),
            audio_only: audio_only.clone(),
            position_ms: position_ms.clone(),
            duration_ms: duration_ms.clone(),
            buffered_ms: buffered_ms.clone(),
            seek_target_ms: seek_target_ms.clone(),
            audio_gen: audio_gen.clone(),
            stop: stop.clone(),
        };

        thread::spawn(move || {
            run_session(
                item,
                state,
                paused,
                audio_only,
                position_ms,
                duration_ms,
                buffered_ms,
                seek_target_ms,
                audio_gen,
                stop,
            );
        });

        p
    }

    pub fn toggle_pause(&self) {
        let was_paused = self.paused.load(Relaxed);
        self.paused.store(!was_paused, Relaxed);
        if !was_paused {
            // Immediately drop queued tail PCM so pause feels instant!
            self.audio_gen.fetch_add(1, Relaxed);
        }
    }

    pub fn seek_to(&self, ms: u32) {
        let dur = self.duration_ms.load(Relaxed);
        if dur == 0 {
            return; // Live stream (non-seekable)
        }
        let clamped = if dur > 1000 { ms.min(dur - 500) } else { ms };
        self.position_ms.store(clamped, Relaxed);
        // Bump audio generation so stale pre-seek audio drops immediately!
        self.audio_gen.fetch_add(1, Relaxed);
        self.seek_target_ms.store(clamped as i64, Relaxed);
    }

    pub fn seek_by(&self, delta_ms: i64) {
        let cur = self.position_ms.load(Relaxed) as i64;
        let next = (cur + delta_ms).max(0) as u32;
        self.seek_to(next);
    }

    pub fn toggle_audio_only(&self) {
        let next = !self.audio_only.load(Relaxed);
        self.audio_only.store(next, Relaxed);
        let mut s = self.state.lock().unwrap();
        s.audio_only = next;
        s.codec_info = if next {
            "AAC Audio · Background".into()
        } else if s.is_live {
            "LIVE HLS · H.264 · AAC".into()
        } else {
            format!("{} H.264 · AAC", s.quality_label)
        };
    }

    pub fn stop(&self) {
        self.stop.store(true, Relaxed);
        self.audio_gen.fetch_add(1, Relaxed);
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Seekable HTTP-Range reader backed by 1 keep-alive TLS socket, a pinned `moov` header cache,
/// and a 256 KiB sliding read-ahead window.
struct HttpRangeReader {
    url: String,
    ua: String,
    client: KeepAliveClient,
    total_size: u64,
    pos: u64,
    header_cache: Vec<u8>,
    win_start: u64,
    win_buf: Vec<u8>,
    stop: Arc<AtomicBool>,
    last_err: Option<String>,
}

impl HttpRangeReader {
    fn new(url: String, ua: String, known_len: u64, stop: Arc<AtomicBool>) -> Result<Self, String> {
        let mut client = KeepAliveClient::new();
        // Fetch initial 256 KiB (gets ftyp + moov + total Content-Range length in 1 round-trip!)
        let end = if known_len > 0 {
            (READ_CHUNK - 1).min(known_len - 1)
        } else {
            READ_CHUNK - 1
        };
        let (first, probed_total) = client
            .get_range_with_total(&url, 0, end, &ua)
            .map_err(|e| format!("Stream open failed: {e}"))?;
        let total_size = probed_total
            .or((known_len > 0).then_some(known_len))
            .unwrap_or(first.len() as u64);
        if first.is_empty() || total_size == 0 {
            return Err("Empty video response from YouTube".into());
        }
        Ok(Self {
            url,
            ua,
            client,
            total_size,
            pos: 0,
            header_cache: first.clone(),
            win_start: 0,
            win_buf: first,
            stop,
            last_err: None,
        })
    }

    fn read_bytes(&mut self, dst: &mut [u8]) -> i32 {
        if self.stop.load(Relaxed) {
            return AVERROR_EOF;
        }
        if self.pos >= self.total_size {
            return AVERROR_EOF;
        }
        let want = dst.len().min((self.total_size - self.pos) as usize);
        if want == 0 {
            return AVERROR_EOF;
        }

        // 1. Fast path: served from pinned header cache (0..header_cache.len())
        if (self.pos as usize) < self.header_cache.len() {
            let off = self.pos as usize;
            let avail = self.header_cache.len() - off;
            let n = want.min(avail);
            dst[..n].copy_from_slice(&self.header_cache[off..off + n]);
            self.pos += n as u64;
            return n as i32;
        }

        // 2. Fast path: served from sliding 256 KiB read-ahead window
        let win_end = self.win_start + self.win_buf.len() as u64;
        if self.pos >= self.win_start && self.pos < win_end {
            let off = (self.pos - self.win_start) as usize;
            let avail = self.win_buf.len() - off;
            let n = want.min(avail);
            dst[..n].copy_from_slice(&self.win_buf[off..off + n]);
            self.pos += n as u64;
            return n as i32;
        }

        // 3. Fetch next 256 KiB chunk over the persistent TLS keep-alive socket (with 3 retries)
        let fetch_start = self.pos;
        let fetch_end = (fetch_start + READ_CHUNK - 1).min(self.total_size - 1);
        for attempt in 0..3 {
            if self.stop.load(Relaxed) {
                return AVERROR_EOF;
            }
            match self
                .client
                .get_range_with_total(&self.url, fetch_start, fetch_end, &self.ua)
            {
                Ok((data, tot)) if !data.is_empty() => {
                    if let Some(t) = tot {
                        if t > self.total_size {
                            self.total_size = t;
                        }
                    }
                    // Extend header cache if this chunk immediately follows header_cache and fits
                    if fetch_start == self.header_cache.len() as u64
                        && (self.header_cache.len() as u64 + data.len() as u64) <= HEADER_CACHE_CAP
                    {
                        self.header_cache.extend_from_slice(&data);
                    }
                    self.win_start = fetch_start;
                    self.win_buf = data;
                    self.last_err = None;
                    let n = want.min(self.win_buf.len());
                    dst[..n].copy_from_slice(&self.win_buf[..n]);
                    self.pos += n as u64;
                    return n as i32;
                }
                Ok(_) => {
                    return AVERROR_EOF;
                }
                Err(e) => {
                    self.last_err = Some(e.to_string());
                    self.client.close();
                    if attempt < 2 {
                        thread::sleep(Duration::from_millis(120));
                    }
                }
            }
        }
        AVERROR_EOF
    }

    fn seek_pos(&mut self, offset: i64, whence: i32) -> i64 {
        let base_whence = whence & !0x20000; // mask AVSEEK_FORCE
        if base_whence == AVSEEK_SIZE {
            return self.total_size as i64;
        }
        let target = match base_whence {
            0 => offset,                         // SEEK_SET
            1 => self.pos as i64 + offset,       // SEEK_CUR
            2 => self.total_size as i64 + offset, // SEEK_END
            _ => return -1,
        };
        if target < 0 || (target as u64) > self.total_size {
            return -1;
        }
        self.pos = target as u64;
        target
    }

    fn buffered_fraction_ms(&self, dur_ms: u32) -> u32 {
        if self.total_size == 0 || dur_ms == 0 {
            return 0;
        }
        let hi = (self.win_start + self.win_buf.len() as u64).max(self.pos).min(self.total_size);
        ((hi as u128 * dur_ms as u128) / self.total_size as u128) as u32
    }
}

/// Live HLS MPEG-TS reader: fetches the 360p muxed H.264 + AAC variant playlist and streams
/// live `.ts` segments continuously over a single persistent keep-alive TLS socket.
struct HttpHlsReader {
    playlist_url: String,
    ua: String,
    client: KeepAliveClient,
    seg_queue: VecDeque<String>,
    last_seq: Option<u64>,
    cur_buf: Vec<u8>,
    cur_off: usize,
    stop: Arc<AtomicBool>,
    last_err: Option<String>,
}

impl HttpHlsReader {
    fn new(master_url: String, ua: String, stop: Arc<AtomicBool>) -> Result<Self, String> {
        let resp = net::get(&master_url, &[("User-Agent", ua.as_str())])
            .map_err(|e| format!("Live manifest failed: {e}"))?;
        if resp.status != 200 {
            return Err(format!("Live manifest HTTP {}", resp.status));
        }
        let text = resp.text();
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        let mut best_url: Option<String> = None;
        let mut best_score = 0i32;
        for i in 0..lines.len() {
            if lines[i].starts_with("#EXT-X-STREAM-INF:") {
                if let Some(next) = lines.get(i + 1) {
                    if !next.is_empty() && !next.starts_with('#') {
                        let info = lines[i];
                        let score = if info.contains("640x360") {
                            100
                        } else if info.contains("426x240") {
                            80
                        } else if info.contains("854x480") {
                            60
                        } else if info.contains("avc1") {
                            40
                        } else {
                            10
                        };
                        if score > best_score {
                            best_score = score;
                            best_url = Some(net::resolve_url(&master_url, next));
                        }
                    }
                }
            }
        }
        let playlist_url = best_url.unwrap_or(master_url);
        let mut r = Self {
            playlist_url,
            ua,
            client: KeepAliveClient::new(),
            seg_queue: VecDeque::new(),
            last_seq: None,
            cur_buf: Vec::new(),
            cur_off: 0,
            stop,
            last_err: None,
        };
        r.refresh_playlist()?;
        if r.seg_queue.is_empty() {
            return Err("Live stream has no active segments".into());
        }
        Ok(r)
    }

    fn refresh_playlist(&mut self) -> Result<(), String> {
        let resp = net::get(&self.playlist_url, &[("User-Agent", self.ua.as_str())])
            .map_err(|e| format!("Live playlist error: {e}"))?;
        if resp.status != 200 {
            return Err(format!("Live playlist HTTP {}", resp.status));
        }
        let text = resp.text();
        let mut base_seq: u64 = 0;
        let mut segs: Vec<(u64, String)> = Vec::new();
        let mut idx: u64 = 0;
        for raw in text.lines() {
            let line = raw.trim();
            if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                if let Ok(n) = v.trim().parse::<u64>() {
                    base_seq = n;
                }
            } else if !line.is_empty() && !line.starts_with('#') {
                segs.push((base_seq + idx, net::resolve_url(&self.playlist_url, line)));
                idx += 1;
            }
        }
        if self.last_seq.is_none() {
            // Start near the live edge (last 2 segments) for crisp startup + low latency
            let start = segs.len().saturating_sub(2);
            for (seq, url) in &segs[start..] {
                self.seg_queue.push_back(url.clone());
                self.last_seq = Some(*seq);
            }
        } else {
            let prev = self.last_seq.unwrap();
            for (seq, url) in segs {
                if seq > prev {
                    self.seg_queue.push_back(url);
                    self.last_seq = Some(seq);
                }
            }
        }
        Ok(())
    }

    fn read_bytes(&mut self, dst: &mut [u8]) -> i32 {
        while !self.stop.load(Relaxed) {
            if self.cur_off < self.cur_buf.len() {
                let avail = self.cur_buf.len() - self.cur_off;
                let n = dst.len().min(avail);
                dst[..n].copy_from_slice(&self.cur_buf[self.cur_off..self.cur_off + n]);
                self.cur_off += n;
                return n as i32;
            }
            if let Some(seg_url) = self.seg_queue.pop_front() {
                for attempt in 0..2 {
                    if self.stop.load(Relaxed) {
                        return AVERROR_EOF;
                    }
                    match self.client.get_full(&seg_url, &self.ua) {
                        Ok(bytes) if !bytes.is_empty() => {
                            self.cur_buf = bytes;
                            self.cur_off = 0;
                            self.last_err = None;
                            break;
                        }
                        Ok(_) => break,
                        Err(e) => {
                            self.last_err = Some(e.to_string());
                            self.client.close();
                            if attempt == 0 {
                                thread::sleep(Duration::from_millis(120));
                            }
                        }
                    }
                }
                continue;
            }
            // Wait briefly for new live segments to appear in playlist
            for _ in 0..8 {
                if self.stop.load(Relaxed) {
                    return AVERROR_EOF;
                }
                match self.refresh_playlist() {
                    Ok(()) if !self.seg_queue.is_empty() => break,
                    Ok(()) => thread::sleep(Duration::from_millis(1200)),
                    Err(e) => {
                        self.last_err = Some(e);
                        thread::sleep(Duration::from_millis(1000));
                    }
                }
            }
            if self.seg_queue.is_empty() {
                return AVERROR_EOF;
            }
        }
        AVERROR_EOF
    }
}

enum StreamReader {
    Mp4(HttpRangeReader),
    HlsLive(HttpHlsReader),
}

impl StreamReader {
    fn read_bytes(&mut self, dst: &mut [u8]) -> i32 {
        match self {
            Self::Mp4(r) => r.read_bytes(dst),
            Self::HlsLive(r) => r.read_bytes(dst),
        }
    }
    fn seek_pos(&mut self, offset: i64, whence: i32) -> i64 {
        match self {
            Self::Mp4(r) => r.seek_pos(offset, whence),
            Self::HlsLive(_) => -1,
        }
    }
    fn buffered_fraction_ms(&self, dur_ms: u32) -> u32 {
        match self {
            Self::Mp4(r) => r.buffered_fraction_ms(dur_ms),
            Self::HlsLive(_) => 0,
        }
    }
    fn total_size(&self) -> u64 {
        match self {
            Self::Mp4(r) => r.total_size,
            Self::HlsLive(_) => 0,
        }
    }
    fn take_last_err(&mut self) -> Option<String> {
        match self {
            Self::Mp4(r) => r.last_err.take(),
            Self::HlsLive(r) => r.last_err.take(),
        }
    }
}

extern "C" fn cb_read(opaque: *mut libc::c_void, buf: *mut u8, buf_size: libc::c_int) -> libc::c_int {
    if opaque.is_null() || buf.is_null() || buf_size <= 0 {
        return AVERROR_EOF;
    }
    let reader = unsafe { &mut *(opaque as *mut StreamReader) };
    let dst = unsafe { std::slice::from_raw_parts_mut(buf, buf_size as usize) };
    reader.read_bytes(dst)
}

extern "C" fn cb_seek(opaque: *mut libc::c_void, offset: i64, whence: libc::c_int) -> i64 {
    if opaque.is_null() {
        return -1;
    }
    let reader = unsafe { &mut *(opaque as *mut StreamReader) };
    reader.seek_pos(offset, whence)
}

struct AudioPacket {
    gen: u32,
    pcm: Vec<u8>,
}

#[allow(clippy::too_many_arguments)]
fn run_session(
    item: VideoItem,
    state: Arc<Mutex<PlayerSnapshot>>,
    paused: Arc<AtomicBool>,
    audio_only: Arc<AtomicBool>,
    position_ms: Arc<AtomicU32>,
    duration_ms: Arc<AtomicU32>,
    buffered_ms: Arc<AtomicU32>,
    seek_target_ms: Arc<AtomicI64>,
    audio_gen: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
) {
    let resolved = match youtube::resolve_video(&item.id) {
        Ok(r) => r,
        Err(e) => {
            violet::log(&format!("kino: resolve {} failed: {e}", item.id));
            let mut s = state.lock().unwrap();
            s.error = Some(e);
            s.status.clear();
            return;
        }
    };

    let is_live = resolved.is_live;
    duration_ms.store(if is_live { 0 } else { resolved.length_secs * 1000 }, Relaxed);
    {
        let mut s = state.lock().unwrap();
        s.title = resolved.title.clone();
        s.author = resolved.author.clone();
        if !resolved.views.is_empty() {
            s.views = resolved.views.clone();
        }
        s.is_live = is_live;
        s.quality_label = resolved.quality_label.clone();
        s.codec_info = if is_live {
            "LIVE HLS · H.264 · AAC".into()
        } else {
            format!("{} H.264 · AAC", resolved.quality_label)
        };
        s.status = if is_live {
            "Connecting to live stream…".into()
        } else {
            "Opening MP4 stream…".into()
        };
    }

    let reader_res = match resolved.stream {
        StreamKind::ProgressiveMp4 { url, content_length } => {
            HttpRangeReader::new(url, resolved.ua.clone(), content_length, stop.clone())
                .map(StreamReader::Mp4)
        }
        StreamKind::HlsLive { manifest_url } => {
            HttpHlsReader::new(manifest_url, resolved.ua.clone(), stop.clone())
                .map(StreamReader::HlsLive)
        }
    };
    let mut reader = Box::new(match reader_res {
        Ok(r) => r,
        Err(e) => {
            violet::log(&format!("kino: open {} failed: {e}", item.id));
            let mut s = state.lock().unwrap();
            s.error = Some(e);
            s.status.clear();
            return;
        }
    });

    let cores = thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let ff_threads = if cores <= 1 { 1 } else { cores.min(4) as libc::c_int };
    let seek_cb: Option<IoSeekFn> = if is_live { None } else { Some(cb_seek) };
    let opaque = (&mut *reader as *mut StreamReader) as *mut libc::c_void;
    let ff = unsafe { ff_open_stream(opaque, cb_read, seek_cb, 640, 360, ff_threads) };
    if ff.is_null() {
        let mut s = state.lock().unwrap();
        s.error = Some("Could not open YouTube video stream".into());
        s.status.clear();
        return;
    }

    let ff_dur = if is_live { 0 } else { unsafe { ff_duration_ms(ff) } };
    let total_dur_ms = if is_live {
        0
    } else if ff_dur > 0 {
        ff_dur as u32
    } else {
        resolved.length_secs * 1000
    };
    duration_ms.store(total_dur_ms, Relaxed);

    let vw = unsafe { ff_video_width(ff) };
    let vh = unsafe { ff_video_height(ff) };
    violet::log(&format!(
        "kino: opened {} ({}x{}, {} ms, {} bytes, live={}, threads={})",
        resolved.id, vw, vh, total_dur_ms, reader.total_size(), is_live, ff_threads
    ));
    {
        let mut s = state.lock().unwrap();
        s.status.clear();
        s.error = None;
    }

    // Dedicated audio writer thread with generation filtering (instant silence on seek/pause!)
    let (aud_tx, aud_rx) = mpsc::sync_channel::<AudioPacket>(24);
    let a_stop = stop.clone();
    let a_paused = paused.clone();
    let a_gen = audio_gen.clone();
    let audio_thread = thread::spawn(move || {
        let mut dev = OpenOptions::new().write(true).open("/dev/violet/audio").ok();
        while !a_stop.load(Relaxed) {
            let pkt = match aud_rx.recv_timeout(Duration::from_millis(30)) {
                Ok(p) => p,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            if pkt.gen != a_gen.load(Relaxed) {
                continue; // Drop stale pre-seek/pre-pause PCM immediately
            }
            let mut off = 0usize;
            while off < pkt.pcm.len() && !a_stop.load(Relaxed) && pkt.gen == a_gen.load(Relaxed) {
                while a_paused.load(Relaxed) && !a_stop.load(Relaxed) && pkt.gen == a_gen.load(Relaxed) {
                    thread::sleep(Duration::from_millis(15));
                }
                if a_stop.load(Relaxed) || pkt.gen != a_gen.load(Relaxed) {
                    break;
                }
                let end = (off + 7680).min(pkt.pcm.len()); // ~40 ms chunks
                if let Some(ref mut f) = dev {
                    if f.write_all(&pkt.pcm[off..end]).is_err() {
                        dev = None;
                    }
                } else {
                    thread::sleep(Duration::from_millis(36));
                }
                off = end;
            }
        }
    });

    // Main continuous decode + A/V pacing + instant in-place seek loop
    let mut ptr: *const u8 = std::ptr::null();
    let mut len: libc::c_int = 0;
    let mut fw: libc::c_int = 0;
    let mut fh: libc::c_int = 0;
    let mut pts_ms: i64 = 0;

    let mut clock_anchor: Option<(Instant, i64)> = None;
    let mut seek_floor_ms: i64 = -1; // Drop pre-roll frames before seek target
    let mut preview_one_frame = false; // Show exact frame when user scrubs while paused!
    let mut skip_nonref = false;
    let mut fps_start = Instant::now();
    let mut fps_frames: u32 = 0;
    let mut cur_gen = audio_gen.load(Relaxed);

    while !stop.load(Relaxed) {
        // 1. Handle seek requests INSTANTLY via av_seek_frame!
        let req_seek = seek_target_ms.swap(-1, Relaxed);
        if req_seek >= 0 && !is_live {
            let ret = unsafe { ff_seek_ms(ff, req_seek) };
            cur_gen = audio_gen.load(Relaxed);
            clock_anchor = None;
            skip_nonref = false;
            unsafe { ff_set_skip_nonref(ff, 0) };
            if ret >= 0 {
                seek_floor_ms = req_seek;
                preview_one_frame = paused.load(Relaxed) && !audio_only.load(Relaxed);
                position_ms.store(req_seek as u32, Relaxed);
                let mut s = state.lock().unwrap();
                s.status.clear();
                s.error = None;
                violet::log(&format!("kino: seek -> {} ms (ok)", req_seek));
            } else {
                preview_one_frame = false;
                violet::log(&format!("kino: seek -> {} ms failed (ret={})", req_seek, ret));
            }
            continue;
        }

        // 2. Handle Pause cleanly (freeze clock without closing stream!)
        if paused.load(Relaxed) && !preview_one_frame {
            let p0 = Instant::now();
            while paused.load(Relaxed) && !stop.load(Relaxed) && seek_target_ms.load(Relaxed) < 0 {
                thread::sleep(Duration::from_millis(20));
            }
            if let Some((ref mut t0, _)) = clock_anchor {
                *t0 += p0.elapsed();
            }
            cur_gen = audio_gen.load(Relaxed);
            continue;
        }

        let is_audio_only = audio_only.load(Relaxed);
        let skip_convert = if seek_floor_ms >= 0 { 1 } else { 0 };
        let kind = unsafe {
            ff_next_ex(
                ff,
                &mut ptr,
                &mut len,
                &mut fw,
                &mut fh,
                &mut pts_ms,
                skip_convert,
                if is_audio_only { 1 } else { 0 },
            )
        };

        // Update buffered progress bar
        buffered_ms.store(reader.buffered_fraction_ms(total_dur_ms), Relaxed);

        if kind == 2 && !ptr.is_null() && len > 0 {
            // Audio PCM packet
            if preview_one_frame {
                continue; // Stay completely silent while decoding paused seek preview frame!
            }
            if seek_floor_ms >= 0 && pts_ms + 40 < seek_floor_ms {
                continue; // Skip pre-roll audio between backward keyframe and exact seek target
            }
            if is_audio_only {
                let (_, m0) = *clock_anchor.get_or_insert((Instant::now(), pts_ms));
                let elapsed = m0 + clock_anchor.unwrap().0.elapsed().as_millis() as i64;
                if pts_ms > elapsed + 220 {
                    thread::sleep(Duration::from_millis(((pts_ms - elapsed - 180).min(150)) as u64));
                }
                if !is_live {
                    position_ms.store(pts_ms.max(0) as u32, Relaxed);
                }
                seek_floor_ms = -1;
            }
            let slice = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
            let pkt = AudioPacket {
                gen: cur_gen,
                pcm: slice.to_vec(),
            };
            // Backpressure gently while watching for seek/pause/stop
            let mut pending = Some(pkt);
            while let Some(p) = pending.take() {
                if stop.load(Relaxed) || seek_target_ms.load(Relaxed) >= 0 || paused.load(Relaxed) {
                    break;
                }
                match aud_tx.try_send(p) {
                    Ok(()) => break,
                    Err(mpsc::TrySendError::Full(p_back)) => {
                        pending = Some(p_back);
                        thread::sleep(Duration::from_millis(8));
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => break,
                }
            }
            continue;
        }

        if kind == 1 && !ptr.is_null() && fw > 0 && fh > 0 {
            // Video frame
            if seek_floor_ms >= 0 && pts_ms + 60 < seek_floor_ms {
                // Fast-forward silently from backward keyframe up to the exact seek target!
                continue;
            }
            if seek_floor_ms >= 0 {
                // First exact frame at or after seek target: anchor clock here!
                seek_floor_ms = -1;
                clock_anchor = Some((Instant::now(), pts_ms));
            }

            if !preview_one_frame {
                let (t0, m0) = *clock_anchor.get_or_insert((Instant::now(), pts_ms));
                let elapsed_ms = m0 + t0.elapsed().as_millis() as i64;

                if pts_ms > elapsed_ms + 4 {
                    let mut rem = (pts_ms - elapsed_ms).min(250);
                    while rem > 0 && !stop.load(Relaxed) && seek_target_ms.load(Relaxed) < 0 && !paused.load(Relaxed) {
                        let step = rem.min(15);
                        thread::sleep(Duration::from_millis(step as u64));
                        rem -= step;
                    }
                    if skip_nonref {
                        skip_nonref = false;
                        unsafe { ff_set_skip_nonref(ff, 0) };
                    }
                } else if elapsed_ms > pts_ms + 140 {
                    if !skip_nonref {
                        skip_nonref = true;
                        unsafe { ff_set_skip_nonref(ff, 1) };
                    }
                    if elapsed_ms > pts_ms + 600 {
                        clock_anchor = Some((Instant::now(), pts_ms));
                    }
                }
            }

            if stop.load(Relaxed) || seek_target_ms.load(Relaxed) >= 0 {
                continue;
            }

            let npx = (fw as usize) * (fh as usize);
            let slice = unsafe { std::slice::from_raw_parts(ptr as *const u32, npx) };
            let frame = VideoFrame {
                w: fw as usize,
                h: fh as usize,
                px: Arc::new(slice.to_vec()),
            };

            fps_frames += 1;
            let dt = fps_start.elapsed().as_millis() as u32;
            let fps_x10 = if dt >= 600 {
                let v = (fps_frames * 10_000) / dt.max(1);
                fps_frames = 0;
                fps_start = Instant::now();
                Some(v)
            } else {
                None
            };

            if !is_live {
                position_ms.store(pts_ms.max(0) as u32, Relaxed);
            }
            {
                let mut s = state.lock().unwrap();
                s.frame = Some(frame);
                s.frame_seq = s.frame_seq.wrapping_add(1);
                if let Some(v) = fps_x10 {
                    s.fps_x10 = v;
                }
            }
            if preview_one_frame {
                preview_one_frame = false;
                clock_anchor = None;
            }
            continue;
        }

        if kind == 3 {
            // Fast-skipped pre-roll frame during seek: stop skipping once we reach target!
            if seek_floor_ms >= 0 && pts_ms + 120 >= seek_floor_ms {
                seek_floor_ms = -1;
                clock_anchor = Some((Instant::now(), pts_ms));
            }
            continue;
        }

        // EOF or network read error: pause cleanly and NEVER reset to 0:00 unless user taps Play at EOF!
        preview_one_frame = false;
        if let Some(err) = reader.take_last_err() {
            violet::log(&format!("kino: stream read error at {} ms: {err}", position_ms.load(Relaxed)));
            let mut s = state.lock().unwrap();
            s.error = Some(format!("Network interrupted: {err}"));
            paused.store(true, Relaxed);
        } else {
            // Natural end of video
            let mut s = state.lock().unwrap();
            s.status = "Ended · tap Play to replay".into();
            paused.store(true, Relaxed);
        }

        // Wait cleanly until user seeks, replays, or leaves
        while !stop.load(Relaxed) {
            if seek_target_ms.load(Relaxed) >= 0 {
                paused.store(false, Relaxed);
                break;
            }
            if !paused.load(Relaxed) {
                // User explicitly tapped Play: replay from 0 if at end, or resume from current position on error
                let cur = position_ms.load(Relaxed);
                let target = if total_dur_ms > 2000 && cur + 2000 >= total_dur_ms { 0 } else { cur };
                seek_target_ms.store(target as i64, Relaxed);
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
    }

    drop(aud_tx);
    let _ = audio_thread.join();
    unsafe { ff_close(ff) };
    // `reader` drops cleanly here AFTER `ff_close`!
    drop(reader);
}

/// Fast aspect-preserving portrait video blit into `dst` (zero per-pixel divisions).
pub fn blit_portrait(c: &mut Canvas, frame: &VideoFrame, dst: Rect) {
    c.fill(dst, 0xFF00_0000);
    if frame.w == 0 || frame.h == 0 || dst.is_empty() {
        return;
    }
    let dw = dst.width() as usize;
    let dh = dst.height() as usize;
    let (fit_w, fit_h) = if frame.w * dh >= frame.h * dw {
        (dw, ((frame.h * dw) / frame.w).max(1).min(dh))
    } else {
        (((frame.w * dh) / frame.h).max(1).min(dw), dh)
    };
    let ox = dst.x0 + ((dw - fit_w) / 2) as i32;
    let oy = dst.y0 + ((dh - fit_h) / 2) as i32;
    let mut sx_lut = vec![0usize; fit_w];
    for x in 0..fit_w {
        sx_lut[x] = ((x * frame.w) / fit_w).min(frame.w - 1);
    }
    let cw = c.w;
    for y in 0..fit_h {
        let sy = ((y * frame.h) / fit_h).min(frame.h - 1);
        let src = &frame.px[sy * frame.w..(sy + 1) * frame.w];
        let dy = (oy + y as i32) as usize;
        if dy >= c.h {
            continue;
        }
        let row = &mut c.px[dy * cw + ox as usize..dy * cw + ox as usize + fit_w];
        for (x, px) in row.iter_mut().enumerate() {
            *px = src[sx_lut[x]];
        }
    }
}

/// Fast L1-tiled 90-degree CW widescreen landscape blit into the 720x1600 portrait screen.
pub fn blit_landscape(c: &mut Canvas, frame: &VideoFrame, bounds: Rect) -> Rect {
    if frame.w == 0 || frame.h == 0 || bounds.is_empty() {
        return bounds;
    }
    let avail_w = bounds.width() as usize;
    let avail_h = bounds.height() as usize;
    let (rot_w, rot_h) = if frame.w * avail_w >= frame.h * avail_h {
        (((frame.h * avail_h) / frame.w).max(1).min(avail_w), avail_h)
    } else {
        (avail_w, ((frame.w * avail_w) / frame.h).max(1).min(avail_h))
    };
    let ox = bounds.x0 + ((avail_w - rot_w) / 2) as i32;
    let oy = bounds.y0 + ((avail_h - rot_h) / 2) as i32;

    let mut sy_lut = vec![0usize; rot_w];
    for dx in 0..rot_w {
        sy_lut[dx] = frame.h - 1 - ((dx * frame.h) / rot_w).min(frame.h - 1);
    }
    let mut sx_lut = vec![0usize; rot_h];
    for dy in 0..rot_h {
        sx_lut[dy] = ((dy * frame.w) / rot_h).min(frame.w - 1);
    }

    let cw = c.w;
    let fw = frame.w;
    let fpx = &frame.px;
    const T: usize = 16;
    let mut ty = 0;
    while ty < rot_h {
        let ty_end = (ty + T).min(rot_h);
        let mut tx = 0;
        while tx < rot_w {
            let tx_end = (tx + T).min(rot_w);
            for dy in ty..ty_end {
                let sx = sx_lut[dy];
                let dst_y = (oy as usize) + dy;
                let dst_row = &mut c.px[dst_y * cw + (ox as usize) + tx..dst_y * cw + (ox as usize) + tx_end];
                for (k, px) in dst_row.iter_mut().enumerate() {
                    let sy = sy_lut[tx + k];
                    *px = fpx[sy * fw + sx];
                }
            }
            tx += T;
        }
        ty += T;
    }

    Rect::new(ox, oy, ox + rot_w as i32, oy + rot_h as i32)
}
