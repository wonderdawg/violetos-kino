//! Kino — Native YouTube cinema & live broadcast client for VioletOS (Moto G Play 2024 & Moto G Pure).
//! - Direct YouTube Innertube Search + Seekable Progressive MP4 & Live HLS MPEG-TS (zero external server)
//! - Chronological Channel RSS Subscriptions (zero algorithmic clutter)
//! - Portrait-first dirty-rect 16:9 player + Landscape Fullscreen + Background Audio via /dev/violet/audio
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use violet::device::{TOUCH_DOWN, TOUCH_MOVE, TOUCH_UP};
use violet::keyboard::{Key, Keyboard};
use violet::{rgb, Canvas, Color, Fonts, Rect, Screen};

mod net;
mod player;
mod thumbs;
mod youtube;

use player::VideoPlayer;
use thumbs::ThumbCache;
use youtube::{VideoItem, DEFAULT_CHANNELS, QUICK_TOPICS};

// Palette: Swiss Cinema Obsidian + Vermilion + Warm Projector Amber
const BG: Color = rgb(0x0C, 0x0C, 0x10);
const SURFACE: Color = rgb(0x16, 0x16, 0x1E);
const SURFACE_HI: Color = rgb(0x22, 0x22, 0x2E);
const BORDER: Color = rgb(0x31, 0x31, 0x42);
const INK: Color = rgb(0xF6, 0xF5, 0xF2);
const MUTED: Color = rgb(0x9A, 0x98, 0xA8);
const CRIMSON: Color = rgb(0xF0, 0x3E, 0x47);
const CRIMSON_DARK: Color = rgb(0x42, 0x15, 0x1A);
const AMBER: Color = rgb(0xF5, 0xA6, 0x23);
const TEAL: Color = rgb(0x34, 0xD3, 0x99);
const BLACK: Color = rgb(0x00, 0x00, 0x00);

// Safe layout geometry (respects 72px Fogona/Moto trusted band + center camera cutout)
const W: i32 = 720;
const H: i32 = 1600;
const HEADER_TOP: i32 = 78;
const HEADER_BOT: i32 = 148;
const TAB_TOP: i32 = 1486;
const BODY_RECT: Rect = Rect::new(0, HEADER_BOT, W, TAB_TOP);
const HOME_BTN: Rect = Rect::new(22, 84, 166, 138);
const RIGHT_BTN: Rect = Rect::new(556, 84, 698, 138);

// Portrait player geometry
const VIDEO_RECT: Rect = Rect::new(0, 152, W, 556); // 720x404 (16:9)
const SCRUB_RECT: Rect = Rect::new(20, 558, 700, 642);
const LANDSCAPE_SCRUB_RECT: Rect = Rect::new(20, 1470, 700, 1590);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Feed,
    Search,
    Channels,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Consent {
    Pending,
    Allowed,
    Denied,
}

enum BgMsg {
    ConsentResult(bool),
    FeedLoaded(Result<Vec<VideoItem>, String>),
    SearchLoaded(String, Result<Vec<VideoItem>, String>),
    ChannelLoaded(usize, Result<Vec<VideoItem>, String>),
}

struct HitTarget {
    rect: Rect,
    action: Action,
}

#[derive(Clone)]
enum Action {
    OpenVideo(VideoItem),
    SelectTopic(String),
    SelectChannel(usize),
}

fn fmt_time(ms: u32) -> String {
    let s = ms / 1000;
    let m = s / 60;
    let rem = s % 60;
    if m >= 60 {
        format!("{}:{:02}:{:02}", m / 60, m % 60, rem)
    } else {
        format!("{m}:{rem:02}")
    }
}

fn main() {
    let mut screen = Screen::open().expect("no screen");
    let events = violet::events().expect("no events");
    let fonts = Fonts::load();
    let thumbs = ThumbCache::new();
    let (tx, rx) = mpsc::channel::<BgMsg>();

    let mut c = screen.canvas();
    let mut consent = Consent::Pending;
    let mut tab = Tab::Feed;
    let mut feed_videos: Vec<VideoItem> = Vec::new();
    let mut feed_status = String::from("Asking for internet permission…");
    let mut search_query = String::new();
    let mut search_videos: Vec<VideoItem> = Vec::new();
    let mut search_status = String::from("Tap the bar above or pick a quick topic");
    let mut keyboard_open = false;
    let mut keyboard = Keyboard::default();

    let mut selected_channel: usize = 0;
    let mut channel_videos: Vec<VideoItem> = Vec::new();
    let mut channel_status = String::new();

    let mut scroll_y: i32 = 0;
    let mut max_scroll: i32 = 0;
    let mut hits: Vec<HitTarget> = Vec::new();

    // Player state
    let mut active_player: Option<VideoPlayer> = None;
    let mut active_video: Option<VideoItem> = None;
    let mut landscape = false;
    let mut hud_until = Instant::now();
    let mut landscape_hud_shown = false;
    let mut last_frame_seq: u64 = 0;
    let mut last_thumb_ver: u64 = 0;
    let mut last_ui_tick = Instant::now();

    // Touch drag & scrub tracking
    let mut touch_down = false;
    let mut down_x = 0i32;
    let mut down_y = 0i32;
    let mut last_y = 0i32;
    let mut dragging = false;
    let mut scrubbing = false;
    let mut scrub_preview_ms: u32 = 0;

    // Request network consent on background thread
    {
        let tx = tx.clone();
        thread::spawn(move || {
            let start = Instant::now();
            loop {
                let ans = violet::sys("consent net");
                match ans.trim() {
                    "allow" => {
                        let _ = tx.send(BgMsg::ConsentResult(true));
                        return;
                    }
                    "deny" => {
                        let _ = tx.send(BgMsg::ConsentResult(false));
                        return;
                    }
                    _ if start.elapsed() > Duration::from_secs(120) => {
                        let _ = tx.send(BgMsg::ConsentResult(false));
                        return;
                    }
                    _ => thread::sleep(Duration::from_millis(180)),
                }
            }
        });
    }

    let load_feed = |tx: &mpsc::Sender<BgMsg>| {
        let tx = tx.clone();
        thread::spawn(move || {
            let res = youtube::search("Blender Open Movie 4K");
            let _ = tx.send(BgMsg::FeedLoaded(res));
        });
    };

    let run_search = |q: String, tx: &mpsc::Sender<BgMsg>| {
        let tx = tx.clone();
        thread::spawn(move || {
            let res = youtube::search(&q);
            let _ = tx.send(BgMsg::SearchLoaded(q, res));
        });
    };

    let load_channel = |idx: usize, tx: &mpsc::Sender<BgMsg>| {
        let tx = tx.clone();
        let ch = DEFAULT_CHANNELS[idx].id;
        thread::spawn(move || {
            let res = youtube::fetch_channel_rss(ch);
            let _ = tx.send(BgMsg::ChannelLoaded(idx, res));
        });
    };

    let mut need_full_redraw = true;
    let mut need_video_redraw = false;

    loop {
        // 1. Drain background worker messages
        while let Ok(msg) = rx.try_recv() {
            match msg {
                BgMsg::ConsentResult(ok) => {
                    if ok {
                        consent = Consent::Allowed;
                        feed_status = "Loading YouTube feed…".into();
                        load_feed(&tx);
                    } else {
                        consent = Consent::Denied;
                        feed_status = "Internet permission denied".into();
                    }
                    need_full_redraw = true;
                }
                BgMsg::FeedLoaded(res) => {
                    match res {
                        Ok(list) => {
                            feed_videos = list;
                            feed_status = if feed_videos.is_empty() {
                                "No videos returned".into()
                            } else {
                                String::new()
                            };
                        }
                        Err(e) => feed_status = e,
                    }
                    need_full_redraw = true;
                }
                BgMsg::SearchLoaded(q, res) => {
                    match res {
                        Ok(list) => {
                            search_videos = list;
                            search_status = if search_videos.is_empty() {
                                format!("No results for \"{q}\"")
                            } else {
                                format!("{} results for \"{q}\"", search_videos.len())
                            };
                        }
                        Err(e) => search_status = e,
                    }
                    scroll_y = 0;
                    need_full_redraw = true;
                }
                BgMsg::ChannelLoaded(idx, res) => {
                    if idx == selected_channel {
                        match res {
                            Ok(list) => {
                                channel_videos = list;
                                channel_status = if channel_videos.is_empty() {
                                    "No recent RSS uploads".into()
                                } else {
                                    String::new()
                                };
                            }
                            Err(e) => channel_status = e,
                        }
                        scroll_y = 0;
                        need_full_redraw = true;
                    }
                }
            }
        }

        // 2. Check thumbnail updates
        let tv = thumbs.version();
        if tv != last_thumb_ver {
            last_thumb_ver = tv;
            if active_player.is_none() || !landscape {
                need_full_redraw = true;
            }
        }

        // 3. Check incoming video frames
        if let Some(ref vp) = active_player {
            let hud_now = landscape && (hud_until > Instant::now() || scrubbing);
            if landscape && landscape_hud_shown && !hud_now {
                // HUD just auto-hid: clear letterbox bars cleanly on the very next frame!
                need_full_redraw = true;
            }
            landscape_hud_shown = hud_now;

            let seq = vp.state.lock().unwrap().frame_seq;
            if seq != last_frame_seq {
                last_frame_seq = seq;
                if vp.paused.load(std::sync::atomic::Ordering::Relaxed) {
                    // Paused seek preview frame arrived: redraw with Play overlay & updated time!
                    need_full_redraw = true;
                } else {
                    need_video_redraw = true;
                }
            }
            if last_ui_tick.elapsed() >= Duration::from_millis(500) {
                last_ui_tick = Instant::now();
                need_full_redraw = true;
            }
        }

        // 4. Render
        if need_full_redraw {
            need_full_redraw = false;
            need_video_redraw = false;
            hits.clear();

            if let Some(ref vp) = active_player {
                let preview = scrubbing.then_some(scrub_preview_ms);
                if landscape {
                    draw_landscape_player(&mut c, &fonts, vp, hud_until > Instant::now() || scrubbing, preview);
                } else {
                    let up_next = match tab {
                        Tab::Feed => &feed_videos,
                        Tab::Search => &search_videos,
                        Tab::Channels => &channel_videos,
                    };
                    draw_portrait_player(&mut c, &fonts, &thumbs, vp, up_next, preview, &mut hits);
                }
            } else {
                max_scroll = draw_browse(
                    &mut c,
                    &fonts,
                    &thumbs,
                    tab,
                    consent,
                    &feed_videos,
                    &feed_status,
                    &search_query,
                    &search_videos,
                    &search_status,
                    keyboard_open,
                    &keyboard,
                    selected_channel,
                    &channel_videos,
                    &channel_status,
                    scroll_y,
                    &mut hits,
                );
                scroll_y = scroll_y.clamp(0, max_scroll);
            }
            screen.show_all(&c);
        } else if need_video_redraw {
            need_video_redraw = false;
            if let Some(ref vp) = active_player {
                if !vp.audio_only.load(std::sync::atomic::Ordering::Relaxed) {
                    let frame = vp.state.lock().unwrap().frame.clone();
                    if let Some(ref f) = frame {
                        if landscape {
                            let dirty = player::blit_landscape(&mut c, f, Rect::new(0, 74, W, H));
                            if hud_until > Instant::now() || scrubbing {
                                draw_landscape_hud(&mut c, &fonts, vp, scrubbing.then_some(scrub_preview_ms));
                                screen.show_all(&c);
                            } else {
                                // Dirty-rect present: skip letterbox bars on Moto G Play uncached scanout!
                                screen.show(&c, dirty);
                            }
                        } else {
                            player::blit_portrait(&mut c, f, VIDEO_RECT);
                            // Dirty-rect present: only copy the 720x404 video region (25% of screen!)
                            screen.show(&c, VIDEO_RECT);
                        }
                    }
                }
            }
        }

        // 5. Poll touch & lifecycle events
        let wait_ms = if active_player.is_some() { 16 } else { 80 };
        match events.recv_timeout(Duration::from_millis(wait_ms)) {
            Ok(e) => {
                if e.focus_gained() {
                    need_full_redraw = true;
                    continue;
                }
                if e.low_memory() {
                    thumbs.clear_if_large();
                    continue;
                }

                match e.kind {
                    TOUCH_DOWN => {
                        touch_down = true;
                        dragging = false;
                        scrubbing = false;
                        down_x = e.x;
                        down_y = e.y;
                        last_y = e.y;
                        if let Some(ref vp) = active_player {
                            let dur = vp.duration_ms.load(std::sync::atomic::Ordering::Relaxed);
                            if dur > 0 {
                                if !landscape && SCRUB_RECT.contains(e.x, e.y) {
                                    scrubbing = true;
                                    let frac = ((e.x - 28).clamp(0, W - 56) as f64) / ((W - 56) as f64);
                                    scrub_preview_ms = (dur as f64 * frac) as u32;
                                    need_full_redraw = true;
                                } else if landscape && hud_until > Instant::now() && LANDSCAPE_SCRUB_RECT.contains(e.x, e.y) {
                                    scrubbing = true;
                                    hud_until = Instant::now() + Duration::from_secs(5);
                                    let frac = ((e.x - 40).clamp(0, 640) as f64) / 640.0;
                                    scrub_preview_ms = (dur as f64 * frac) as u32;
                                    need_full_redraw = true;
                                }
                            }
                        } else if keyboard_open {
                            if let Some(k) = keyboard.key_at(e.x, e.y) {
                                keyboard.pressed = Some(k);
                                need_full_redraw = true;
                            }
                        }
                    }
                    TOUCH_MOVE if touch_down => {
                        if scrubbing {
                            if let Some(ref vp) = active_player {
                                let dur = vp.duration_ms.load(std::sync::atomic::Ordering::Relaxed);
                                if dur > 0 {
                                    let frac = if landscape {
                                        hud_until = Instant::now() + Duration::from_secs(5);
                                        ((e.x - 40).clamp(0, 640) as f64) / 640.0
                                    } else {
                                        ((e.x - 28).clamp(0, W - 56) as f64) / ((W - 56) as f64)
                                    };
                                    scrub_preview_ms = (dur as f64 * frac) as u32;
                                    need_full_redraw = true;
                                }
                            }
                            continue;
                        }
                        let dy = e.y - last_y;
                        if (e.y - down_y).abs() > 18 || (e.x - down_x).abs() > 18 {
                            dragging = true;
                        }
                        if dragging && active_player.is_none() && !keyboard_open && BODY_RECT.contains(down_x, down_y) {
                            scroll_y = (scroll_y - dy).clamp(0, max_scroll);
                            last_y = e.y;
                            need_full_redraw = true;
                        }
                    }
                    TOUCH_UP if touch_down => {
                        touch_down = false;
                        if keyboard.pressed.is_some() {
                            keyboard.pressed = None;
                            need_full_redraw = true;
                        }
                        if scrubbing {
                            scrubbing = false;
                            if let Some(ref vp) = active_player {
                                vp.seek_to(scrub_preview_ms);
                                need_full_redraw = true;
                            }
                            continue;
                        }
                        if dragging {
                            dragging = false;
                            continue;
                        }
                        let (x, y) = (down_x, down_y);

                        // Handle Player touches
                        if let Some(ref vp) = active_player {
                            if landscape {
                                if hud_until <= Instant::now() {
                                    hud_until = Instant::now() + Duration::from_secs(5);
                                    need_full_redraw = true;
                                } else {
                                    hud_until = Instant::now() + Duration::from_secs(5);
                                    if Rect::new(20, 84, 180, 156).contains(x, y) {
                                        landscape = false;
                                        need_full_redraw = true;
                                    } else if Rect::new(520, 84, 700, 156).contains(x, y) {
                                        vp.toggle_audio_only();
                                        need_full_redraw = true;
                                    } else if Rect::new(220, 680, 500, 920).contains(x, y) {
                                        vp.toggle_pause();
                                        need_full_redraw = true;
                                    } else if LANDSCAPE_SCRUB_RECT.contains(x, y) {
                                        let dur = vp.duration_ms.load(std::sync::atomic::Ordering::Relaxed);
                                        if dur > 0 {
                                            let frac = ((x - 40).clamp(0, 640) as f64) / 640.0;
                                            vp.seek_to((dur as f64 * frac) as u32);
                                            need_full_redraw = true;
                                        }
                                    } else {
                                        hud_until = Instant::now();
                                        need_full_redraw = true;
                                    }
                                }
                                continue;
                            }

                            // Portrait Player touches
                            if HOME_BTN.contains(x, y) {
                                vp.stop();
                                active_player = None;
                                active_video = None;
                                need_full_redraw = true;
                                continue;
                            }
                            if RIGHT_BTN.contains(x, y) {
                                violet::home();
                                continue;
                            }
                            if VIDEO_RECT.contains(x, y) {
                                vp.toggle_pause();
                                need_full_redraw = true;
                                continue;
                            }
                            if SCRUB_RECT.contains(x, y) {
                                let dur = vp.duration_ms.load(std::sync::atomic::Ordering::Relaxed);
                                if dur > 0 {
                                    let frac = ((x - 28).clamp(0, W - 56) as f64) / ((W - 56) as f64);
                                    vp.seek_to((dur as f64 * frac) as u32);
                                    need_full_redraw = true;
                                }
                                continue;
                            }
                            // Transport row y = 648..728
                            if Rect::new(24, 648, 134, 728).contains(x, y) {
                                vp.seek_by(-10_000);
                                need_full_redraw = true;
                                continue;
                            }
                            if Rect::new(146, 648, 286, 728).contains(x, y) {
                                vp.toggle_pause();
                                need_full_redraw = true;
                                continue;
                            }
                            if Rect::new(298, 648, 408, 728).contains(x, y) {
                                vp.seek_by(10_000);
                                need_full_redraw = true;
                                continue;
                            }
                            if Rect::new(422, 648, 566, 728).contains(x, y) {
                                vp.toggle_audio_only();
                                need_full_redraw = true;
                                continue;
                            }
                            if Rect::new(578, 648, 696, 728).contains(x, y) {
                                landscape = true;
                                hud_until = Instant::now() + Duration::from_secs(5);
                                need_full_redraw = true;
                                continue;
                            }
                            // Up next video taps
                            for ht in &hits {
                                if ht.rect.contains(x, y) {
                                    if let Action::OpenVideo(ref v) = ht.action {
                                        vp.stop();
                                        let chosen = v.clone();
                                        active_video = Some(chosen.clone());
                                        active_player = Some(VideoPlayer::start(chosen));
                                        last_frame_seq = 0;
                                        need_full_redraw = true;
                                        break;
                                    }
                                }
                            }
                            continue;
                        }

                        // Browse mode touches
                        if HOME_BTN.contains(x, y) {
                            violet::home();
                            continue;
                        }
                        if RIGHT_BTN.contains(x, y) {
                            if tab == Tab::Feed && consent == Consent::Allowed {
                                feed_status = "Refreshing feed…".into();
                                load_feed(&tx);
                                need_full_redraw = true;
                            } else if tab == Tab::Search {
                                keyboard_open = !keyboard_open;
                                need_full_redraw = true;
                            } else if tab == Tab::Channels && consent == Consent::Allowed {
                                channel_status = "Refreshing RSS…".into();
                                load_channel(selected_channel, &tx);
                                need_full_redraw = true;
                            }
                            continue;
                        }

                        // On-screen keyboard when open
                        if keyboard_open {
                            if let Some(k) = keyboard.key_at(x, y) {
                                if k == Key::Go {
                                    keyboard_open = false;
                                    let q = search_query.trim().to_string();
                                    if !q.is_empty() && consent == Consent::Allowed {
                                        search_status = format!("Searching \"{q}\"…");
                                        run_search(q, &tx);
                                    }
                                } else {
                                    keyboard.press(k, &mut search_query, 60);
                                }
                                need_full_redraw = true;
                                continue;
                            }
                            // Tapping Go button in search bar or outside keyboard closes keyboard
                            if Rect::new(560, 166, 696, 232).contains(x, y) {
                                keyboard_open = false;
                                let q = search_query.trim().to_string();
                                if !q.is_empty() && consent == Consent::Allowed {
                                    search_status = format!("Searching \"{q}\"…");
                                    run_search(q, &tx);
                                }
                                need_full_redraw = true;
                                continue;
                            }
                            if y < 1050 && !Rect::new(24, 166, 550, 232).contains(x, y) {
                                keyboard_open = false;
                                need_full_redraw = true;
                                continue;
                            }
                        }

                        // Search bar tap on Search tab
                        if tab == Tab::Search && Rect::new(24, 166, 550, 232).contains(x, y) {
                            keyboard_open = true;
                            need_full_redraw = true;
                            continue;
                        }
                        if tab == Tab::Search && Rect::new(560, 166, 696, 232).contains(x, y) {
                            keyboard_open = false;
                            let q = search_query.trim().to_string();
                            if !q.is_empty() && consent == Consent::Allowed {
                                search_status = format!("Searching \"{q}\"…");
                                run_search(q, &tx);
                                need_full_redraw = true;
                            }
                            continue;
                        }

                        // Bottom tab bar
                        if y >= TAB_TOP {
                            let new_tab = if x < W / 3 {
                                Tab::Feed
                            } else if x < (2 * W) / 3 {
                                Tab::Search
                            } else {
                                Tab::Channels
                            };
                            if new_tab != tab {
                                tab = new_tab;
                                scroll_y = 0;
                                keyboard_open = false;
                                if tab == Tab::Channels
                                    && channel_videos.is_empty()
                                    && consent == Consent::Allowed
                                {
                                    channel_status = format!("Loading {} RSS…", DEFAULT_CHANNELS[selected_channel].name);
                                    load_channel(selected_channel, &tx);
                                }
                                need_full_redraw = true;
                            }
                            continue;
                        }

                        // Dynamic body hit targets
                        for ht in &hits {
                            if ht.rect.contains(x, y) {
                                match &ht.action {
                                    Action::OpenVideo(v) => {
                                        let chosen = v.clone();
                                        active_video = Some(chosen.clone());
                                        active_player = Some(VideoPlayer::start(chosen));
                                        landscape = false;
                                        last_frame_seq = 0;
                                        need_full_redraw = true;
                                    }
                                    Action::SelectTopic(t) => {
                                        search_query = t.clone();
                                        keyboard_open = false;
                                        if consent == Consent::Allowed {
                                            search_status = format!("Searching \"{t}\"…");
                                            run_search(t.clone(), &tx);
                                        }
                                        need_full_redraw = true;
                                    }
                                    Action::SelectChannel(idx) => {
                                        selected_channel = *idx;
                                        channel_videos.clear();
                                        if consent == Consent::Allowed {
                                            channel_status = format!("Loading {} RSS…", DEFAULT_CHANNELS[*idx].name);
                                            load_channel(*idx, &tx);
                                        }
                                        need_full_redraw = true;
                                    }
                                }
                                break;
                            }
                        }
                    }
                    _ => {}
                }
            }
            Err(_) => {}
        }
    }
    let _ = active_video;
}

/// Crisp, clean red Play icon: rounded vivid red badge with optically centered white Play triangle.
fn draw_kino_emblem(c: &mut Canvas, cx: f32, cy: f32, sz: f32) {
    let w = sz * 1.18;
    let h = sz * 0.82;
    let r = Rect::new(
        (cx - w * 0.5).round() as i32,
        (cy - h * 0.5).round() as i32,
        (cx + w * 0.5).round() as i32,
        (cy + h * 0.5).round() as i32,
    );
    let rad = (h * 0.27).max(6.0);
    c.round_rect(r, rad, CRIMSON);

    // Optically centered equilateral white Play triangle
    let th = h * 0.27;
    let tx0 = cx - h * 0.17;
    let tx1 = cx + h * 0.30;
    c.triangle([[tx0, cy - th], [tx0, cy + th], [tx1, cy]], INK);
}

fn draw_header(c: &mut Canvas, fonts: &Fonts, left_label: &str, title: &str, right_label: &str) {
    c.fill(Rect::new(0, 0, W, HEADER_BOT), BG);
    c.fill(Rect::new(0, HEADER_BOT - 1, W, HEADER_BOT), BORDER);

    let pill = fonts.medium(24.0);
    c.round_rect(HOME_BTN, 20.0, SURFACE_HI);
    pill.centered(c, left_label, HOME_BTN.x0, HOME_BTN.x1, HOME_BTN.y0 + 35, INK);

    let title_f = fonts.bold(32.0);
    let tw = title_f.width(title);
    if title == "Kino" {
        let icon_sz = 38.0f32;
        let icon_w = (icon_sz * 1.18).round() as i32;
        let gap = 14;
        let total = icon_w + gap + tw;
        let start_x = ((W - total) / 2).max(HOME_BTN.x1 + 12);
        let cy = (HEADER_TOP + HEADER_BOT) as f32 * 0.5 - 2.0;
        draw_kino_emblem(c, start_x as f32 + icon_w as f32 * 0.5, cy, icon_sz);
        title_f.draw(c, title, start_x + icon_w + gap, HEADER_TOP + 42, INK);
    } else {
        let tx = (W - tw) / 2;
        title_f.draw(c, title, tx.max(HOME_BTN.x1 + 12), HEADER_TOP + 42, INK);
    }

    if !right_label.is_empty() {
        c.round_rect(RIGHT_BTN, 20.0, SURFACE_HI);
        pill.centered(c, right_label, RIGHT_BTN.x0, RIGHT_BTN.x1, RIGHT_BTN.y0 + 35, CRIMSON);
    }
}

fn draw_tabs(c: &mut Canvas, fonts: &Fonts, active: Tab) {
    c.fill(Rect::new(0, TAB_TOP, W, H), SURFACE);
    c.fill(Rect::new(0, TAB_TOP, W, TAB_TOP + 2), BORDER);
    let labels = [(Tab::Feed, "Feed"), (Tab::Search, "Search"), (Tab::Channels, "RSS Subs")];
    let f = fonts.bold(28.0);
    let slot_w = W / 3;
    for (i, (t, lbl)) in labels.iter().enumerate() {
        let x0 = i as i32 * slot_w;
        let x1 = x0 + slot_w;
        let is_on = *t == active;
        if is_on {
            c.round_rect(Rect::new(x0 + 18, TAB_TOP + 16, x1 - 18, TAB_TOP + 92), 22.0, CRIMSON_DARK);
            c.fill(Rect::new(x0 + 70, TAB_TOP + 2, x1 - 70, TAB_TOP + 6), CRIMSON);
        }
        f.centered(c, lbl, x0, x1, TAB_TOP + 64, if is_on { INK } else { MUTED });
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_browse(
    c: &mut Canvas,
    fonts: &Fonts,
    thumbs: &ThumbCache,
    tab: Tab,
    consent: Consent,
    feed: &[VideoItem],
    feed_status: &str,
    search_query: &str,
    search_results: &[VideoItem],
    search_status: &str,
    keyboard_open: bool,
    keyboard: &Keyboard,
    selected_channel: usize,
    channel_videos: &[VideoItem],
    channel_status: &str,
    scroll_y: i32,
    hits: &mut Vec<HitTarget>,
) -> i32 {
    c.fill(c.bounds(), BG);
    let right_lbl = match tab {
        Tab::Feed => "Refresh",
        Tab::Search => if keyboard_open { "Hide" } else { "Type" },
        Tab::Channels => "Refresh",
    };
    draw_header(c, fonts, "‹ Home", "Kino", right_lbl);

    let title_f = fonts.bold(28.0);
    let meta_f = fonts.regular(22.0);
    let badge_f = fonts.bold(20.0);

    let body_clip = if keyboard_open {
        Rect::new(0, HEADER_BOT, W, 1060)
    } else {
        BODY_RECT
    };
    c.set_clip(body_clip);

    let mut y = HEADER_BOT + 18 - scroll_y;

    if consent != Consent::Allowed {
        c.round_rect(Rect::new(28, HEADER_BOT + 40, W - 28, HEADER_BOT + 280), 22.0, SURFACE);
        draw_kino_emblem(c, (W / 2) as f32, (HEADER_BOT + 114) as f32, 74.0);
        title_f.centered(c, feed_status, 40, W - 40, HEADER_BOT + 194, INK);
        meta_f.centered(
            c,
            "Kino connects directly to YouTube over HTTPS.",
            40,
            W - 40,
            HEADER_BOT + 236,
            MUTED,
        );
        c.reset_clip();
        draw_tabs(c, fonts, tab);
        return 0;
    }

    match tab {
        Tab::Feed => {
            // Subtle Moto G Play cinema ribbon
            c.round_rect(Rect::new(24, y, W - 24, y + 54), 16.0, SURFACE);
            badge_f.draw(c, "KINO DIRECT  ·  360p H.264 · LIVE HLS · FULL SEEK", 44, y + 34, AMBER);
            y += 72;

            if feed.is_empty() {
                title_f.draw(c, feed_status, 32, y + 50, MUTED);
            } else {
                for v in feed {
                    draw_video_card(c, &title_f, &meta_f, &badge_f, thumbs, v, y, body_clip, hits);
                    y += 304;
                }
            }
        }
        Tab::Search => {
            // Fixed search bar at top of Search tab (unscrolled)
            let bar_y = HEADER_BOT + 18;
            let bar = Rect::new(24, bar_y, 550, bar_y + 66);
            c.round_rect(bar, 20.0, SURFACE_HI);
            if search_query.is_empty() {
                meta_f.draw(c, "Search YouTube…", bar.x0 + 22, bar.y0 + 42, MUTED);
            } else {
                let shown = title_f.fit(search_query, bar.width() - 40);
                title_f.draw(c, &shown, bar.x0 + 22, bar.y0 + 44, INK);
            }
            let go = Rect::new(560, bar_y, W - 24, bar_y + 66);
            c.round_rect(go, 20.0, CRIMSON);
            fonts.bold(26.0).centered(c, "Go", go.x0, go.x1, go.y0 + 43, INK);

            // Scrollable area below search bar
            let list_clip = Rect::new(0, bar_y + 78, W, body_clip.y1);
            c.set_clip(list_clip);
            y = bar_y + 84 - scroll_y;

            // Quick topic chips (2 rows of 3)
            let chip_w = 216;
            for (i, topic) in QUICK_TOPICS.iter().enumerate() {
                let col = (i % 3) as i32;
                let row = (i / 3) as i32;
                let rx = 24 + col * (chip_w + 12);
                let ry = y + row * 64;
                let r = Rect::new(rx, ry, rx + chip_w, ry + 52);
                if r.y1 >= list_clip.y0 && r.y0 <= list_clip.y1 {
                    c.round_rect(r, 16.0, SURFACE_HI);
                    let lbl = badge_f.fit(topic, chip_w - 20);
                    badge_f.centered(c, &lbl, r.x0, r.x1, r.y0 + 34, INK);
                    hits.push(HitTarget {
                        rect: r.intersect(list_clip),
                        action: Action::SelectTopic((*topic).to_string()),
                    });
                }
            }
            y += 144;

            if !search_status.is_empty() {
                meta_f.draw(c, search_status, 28, y + 24, MUTED);
                y += 44;
            }
            for v in search_results {
                draw_video_card(c, &title_f, &meta_f, &badge_f, thumbs, v, y, list_clip, hits);
                y += 304;
            }
        }
        Tab::Channels => {
            // Channel selector pills
            let pill_w = 216;
            for (i, ch) in DEFAULT_CHANNELS.iter().enumerate() {
                let col = (i % 3) as i32;
                let row = (i / 3) as i32;
                let rx = 24 + col * (pill_w + 12);
                let ry = y + row * 64;
                let r = Rect::new(rx, ry, rx + pill_w, ry + 52);
                if r.y1 >= body_clip.y0 && r.y0 <= body_clip.y1 {
                    let is_on = i == selected_channel;
                    c.round_rect(r, 16.0, if is_on { CRIMSON } else { SURFACE_HI });
                    badge_f.centered(c, ch.name, r.x0, r.x1, r.y0 + 34, INK);
                    hits.push(HitTarget {
                        rect: r.intersect(body_clip),
                        action: Action::SelectChannel(i),
                    });
                }
            }
            y += 146;

            let sub_info = format!(
                "{}  ·  Chronological RSS Feed (No Algorithm)",
                DEFAULT_CHANNELS[selected_channel].handle
            );
            meta_f.draw(c, &sub_info, 28, y + 22, TEAL);
            y += 46;

            if channel_videos.is_empty() {
                title_f.draw(c, channel_status, 32, y + 48, MUTED);
            } else {
                for v in channel_videos {
                    draw_video_card(c, &title_f, &meta_f, &badge_f, thumbs, v, y, body_clip, hits);
                    y += 304;
                }
            }
        }
    }

    let content_bottom = y + scroll_y + 24;
    let max_s = (content_bottom - body_clip.y1).max(0);

    c.reset_clip();
    if keyboard_open {
        keyboard.draw(c, fonts);
    } else {
        draw_tabs(c, fonts, tab);
    }
    max_s
}

#[allow(clippy::too_many_arguments)]
fn draw_video_card(
    c: &mut Canvas,
    title_f: &violet::Face,
    meta_f: &violet::Face,
    badge_f: &violet::Face,
    thumbs: &ThumbCache,
    v: &VideoItem,
    y: i32,
    clip: Rect,
    hits: &mut Vec<HitTarget>,
) {
    let card = Rect::new(24, y, W - 24, y + 286);
    if card.y1 < clip.y0 || card.y0 > clip.y1 {
        return;
    }
    c.round_rect(card, 22.0, SURFACE);

    // 16:9 thumbnail box inside top of card (left-aligned compact horizontal OR rich large banner)
    // Large 16:9 cinema-style card: thumb 336x189 on left? No — 640x180 or 320x180 left + text right?
    // Even cleaner on 720px screen: 304x171 16:9 thumb on left + crisp wrapped title on right, OR full-width 16:9 thumb!
    // Actually 304x171 left + 2-line title + meta on right fits 4+ cards per screen AND decodes tiny JPEGs fast!
    // Let's use clean wide-thumb card: top-left 320x180 thumb (exact mqdefault 1:1!) + text right + bottom meta bar!
    let thumb_rect = Rect::new(card.x0 + 16, card.y0 + 16, card.x0 + 336, card.y0 + 196);
    if let Some(t) = thumbs.get_or_request(&v.id, &v.thumb_url()) {
        thumbs::blit_rounded(c, &t, thumb_rect, 14);
    } else {
        c.round_rect(thumb_rect, 14.0, SURFACE_HI);
        // Subtle play glyph placeholder
        let cx = (thumb_rect.x0 + thumb_rect.x1) / 2;
        let cy = (thumb_rect.y0 + thumb_rect.y1) / 2;
        c.circle(cx as f32, cy as f32, 26.0, CRIMSON_DARK);
        c.triangle(
            [
                [(cx - 7) as f32, (cy - 11) as f32],
                [(cx - 7) as f32, (cy + 11) as f32],
                [(cx + 12) as f32, cy as f32],
            ],
            CRIMSON,
        );
    }

    // Duration pill on thumbnail bottom-right
    if !v.duration.is_empty() {
        let dw = badge_f.width(&v.duration) + 18;
        let pill = Rect::new(
            thumb_rect.x1 - dw - 8,
            thumb_rect.y1 - 34,
            thumb_rect.x1 - 8,
            thumb_rect.y1 - 8,
        );
        c.round_rect_alpha(pill, 8.0, BLACK, 0.78);
        badge_f.centered(c, &v.duration, pill.x0, pill.x1, pill.y0 + 20, INK);
    }

    // Wrapped title to the right of thumbnail (up to 4 lines)
    let tx = thumb_rect.x1 + 18;
    let tw = card.x1 - tx - 16;
    let lines = wrap_text(title_f, &v.title, tw, 4);
    for (i, line) in lines.iter().enumerate() {
        title_f.draw(c, line, tx, card.y0 + 46 + (i as i32) * 34, INK);
    }

    // Bottom channel + views strip
    let meta = meta_f.fit(&v.meta_line(), card.width() - 36);
    meta_f.draw(c, &meta, card.x0 + 18, card.y0 + 242, MUTED);

    // Subtle tap-to-watch accent indicator
    c.fill(Rect::new(card.x0 + 18, card.y1 - 18, card.x0 + 64, card.y1 - 14), CRIMSON);

    hits.push(HitTarget {
        rect: card.intersect(clip),
        action: Action::OpenVideo(v.clone()),
    });
}

fn draw_portrait_player(
    c: &mut Canvas,
    fonts: &Fonts,
    thumbs: &ThumbCache,
    vp: &VideoPlayer,
    up_next: &[VideoItem],
    scrub_preview: Option<u32>,
    hits: &mut Vec<HitTarget>,
) {
    c.fill(c.bounds(), BG);
    draw_header(c, fonts, "‹ Back", "Now Playing", "Bg Play");

    let snap = vp.state.lock().unwrap();
    let current_id = snap.video_id.clone();
    let title = snap.title.clone();
    let author = snap.author.clone();
    let views = snap.views.clone();
    let status = snap.status.clone();
    let error = snap.error.clone();
    let codec_info = snap.codec_info.clone();
    let is_audio_only = snap.audio_only;
    let is_live = snap.is_live;
    let qual_label = if is_audio_only {
        "Audio".to_string()
    } else {
        snap.quality_label.clone()
    };
    let fps_x10 = snap.fps_x10;
    let frame = snap.frame.clone();
    drop(snap);

    // Video canvas (720x404, 16:9)
    if is_audio_only {
        c.fill(VIDEO_RECT, SURFACE);
        let cx = W / 2;
        let cy = (VIDEO_RECT.y0 + VIDEO_RECT.y1) / 2;
        draw_kino_emblem(c, cx as f32, (cy - 54) as f32, 92.0);
        c.round_rect(Rect::new(cx - 126, cy + 16, cx + 126, cy + 72), 28.0, CRIMSON);
        c.round_rect(Rect::new(cx - 123, cy + 19, cx + 123, cy + 69), 25.0, CRIMSON_DARK);
        fonts.bold(24.0).centered(c, "AUDIO ONLY", cx - 120, cx + 120, cy + 52, INK);
        fonts
            .regular(22.0)
            .centered(c, "Tap 'Bg Play' to listen in the background", 0, W, cy + 114, MUTED);
    } else if let Some(ref f) = frame {
        player::blit_portrait(c, f, VIDEO_RECT);
    } else {
        c.fill(VIDEO_RECT, BLACK);
        let msg = error.as_deref().unwrap_or(if status.is_empty() { "Loading…" } else { &status });
        let f = fonts.medium(26.0);
        let fitted = f.fit(msg, W - 64);
        f.centered(c, &fitted, 0, W, (VIDEO_RECT.y0 + VIDEO_RECT.y1) / 2 + 10, if error.is_some() { CRIMSON } else { MUTED });
    }

    let is_paused = vp.paused.load(std::sync::atomic::Ordering::Relaxed);
    if is_paused && !is_audio_only {
        let cx = W / 2;
        let cy = (VIDEO_RECT.y0 + VIDEO_RECT.y1) / 2;
        c.circle(cx as f32, cy as f32, 42.0, CRIMSON_DARK);
        c.triangle(
            [
                [(cx - 12) as f32, (cy - 18) as f32],
                [(cx - 12) as f32, (cy + 18) as f32],
                [(cx + 20) as f32, cy as f32],
            ],
            INK,
        );
    }

    // Scrub bar + timestamps (shows live preview while finger drags!)
    let pos_ms = scrub_preview.unwrap_or_else(|| vp.position_ms.load(std::sync::atomic::Ordering::Relaxed));
    let dur_ms = vp.duration_ms.load(std::sync::atomic::Ordering::Relaxed);
    let buf_ms = vp.buffered_ms.load(std::sync::atomic::Ordering::Relaxed);

    let bar_y = 592;
    let bar_h = if scrub_preview.is_some() { 14 } else { 10 };
    let bar_r = Rect::new(28, bar_y, W - 28, bar_y + bar_h);
    c.round_rect(bar_r, (bar_h / 2) as f32, SURFACE_HI);
    if is_live {
        c.round_rect(bar_r, (bar_h / 2) as f32, CRIMSON);
        c.circle(bar_r.x1 as f32, (bar_y + bar_h / 2) as f32, 11.0, INK);
    } else if dur_ms > 0 {
        let bw = ((buf_ms.min(dur_ms) as u64 * bar_r.width() as u64) / dur_ms as u64) as i32;
        if bw > 0 {
            c.round_rect(Rect::new(bar_r.x0, bar_r.y0, bar_r.x0 + bw, bar_r.y1), (bar_h / 2) as f32, BORDER);
        }
        let pw = ((pos_ms.min(dur_ms) as u64 * bar_r.width() as u64) / dur_ms as u64) as i32;
        if pw > 0 {
            c.round_rect(Rect::new(bar_r.x0, bar_r.y0, bar_r.x0 + pw, bar_r.y1), (bar_h / 2) as f32, CRIMSON);
        }
        let thumb_r = if scrub_preview.is_some() { 16.0 } else { 12.0 };
        c.circle((bar_r.x0 + pw) as f32, (bar_y + bar_h / 2) as f32, thumb_r, INK);
    }

    let small = fonts.regular(22.0);
    if is_live {
        c.circle(36.0, 626.0, 6.0, CRIMSON);
        fonts.bold(22.0).draw(c, "LIVE", 50, 634, CRIMSON);
    } else {
        let time_str = if scrub_preview.is_some() {
            format!("Seek -> {} / {}", fmt_time(pos_ms), fmt_time(dur_ms))
        } else {
            format!("{} / {}", fmt_time(pos_ms), fmt_time(dur_ms))
        };
        small.draw(c, &time_str, 28, 634, if scrub_preview.is_some() { CRIMSON } else { INK });
    }
    let telemetry = if fps_x10 > 0 && !is_audio_only {
        format!("{codec_info} · {}.{} fps", fps_x10 / 10, fps_x10 % 10)
    } else {
        codec_info
    };
    let tw = small.width(&telemetry);
    small.draw(c, &telemetry, (W - 28 - tw).max(200), 634, TEAL);

    // Transport buttons row (y = 648..728)
    let btn_f = fonts.bold(24.0);
    let btns = [
        (Rect::new(24, 648, 134, 728), "« 10s", SURFACE_HI, INK),
        (Rect::new(298, 648, 408, 728), "10s »", SURFACE_HI, INK),
        (Rect::new(422, 648, 566, 728), &qual_label, SURFACE_HI, TEAL),
        (Rect::new(578, 648, 696, 728), "Full", SURFACE_HI, INK),
    ];
    for (r, lbl, bg, ink) in btns {
        c.round_rect(r, 20.0, bg);
        btn_f.centered(c, lbl, r.x0, r.x1, r.y0 + 48, ink);
    }
    let play_btn = Rect::new(146, 648, 286, 728);
    c.round_rect(play_btn, 20.0, CRIMSON);
    if is_paused {
        c.triangle(
            [
                [172.0, 675.0],
                [172.0, 701.0],
                [194.0, 688.0],
            ],
            INK,
        );
        btn_f.draw(c, "Play", 206, 696, INK);
    } else {
        c.round_rect(Rect::new(165, 675, 173, 701), 2.0, INK);
        c.round_rect(Rect::new(178, 675, 186, 701), 2.0, INK);
        btn_f.draw(c, "Pause", 198, 696, INK);
    }

    // Video title & author block
    let tf = fonts.bold(30.0);
    let tlines = wrap_text(&tf, &title, W - 56, 2);
    let mut y = 772;
    for l in &tlines {
        tf.draw(c, l, 28, y, INK);
        y += 38;
    }
    let meta = if views.is_empty() {
        author
    } else {
        format!("{author}  ·  {views}")
    };
    small.draw(c, &small.fit(&meta, W - 56), 28, y + 6, MUTED);
    y += 34;

    if let Some(ref e) = error {
        c.round_rect(Rect::new(24, y, W - 24, y + 54), 14.0, CRIMSON_DARK);
        small.draw(c, &small.fit(e, W - 80), 42, y + 35, INK);
        y += 68;
    }

    c.fill(Rect::new(24, y + 4, W - 24, y + 6), BORDER);
    y += 28;
    fonts.bold(24.0).draw(c, "Up Next", 28, y + 12, MUTED);
    y += 28;

    // Compact Up Next list (excludes the currently playing video!)
    let list_clip = Rect::new(0, y, W, H - 16);
    c.set_clip(list_clip);
    let row_title = fonts.bold(24.0);
    let row_meta = fonts.regular(20.0);
    for v in up_next.iter().filter(|v| v.id != current_id).take(6) {
        if y + 120 > H {
            break;
        }
        let r = Rect::new(24, y, W - 24, y + 114);
        c.round_rect(r, 18.0, SURFACE);
        let tr = Rect::new(r.x0 + 12, r.y0 + 12, r.x0 + 172, r.y0 + 102);
        if let Some(t) = thumbs.get_or_request(&v.id, &v.thumb_url()) {
            thumbs::blit_rounded(c, &t, tr, 10);
        } else {
            c.round_rect(tr, 10.0, SURFACE_HI);
        }
        let tx = tr.x1 + 14;
        let tw = r.x1 - tx - 12;
        let ls = wrap_text(&row_title, &v.title, tw, 2);
        for (i, l) in ls.iter().enumerate() {
            row_title.draw(c, l, tx, r.y0 + 36 + i as i32 * 28, INK);
        }
        row_meta.draw(c, &row_meta.fit(&v.meta_line(), tw), tx, r.y0 + 96, MUTED);
        hits.push(HitTarget {
            rect: r.intersect(list_clip),
            action: Action::OpenVideo(v.clone()),
        });
        y += 126;
    }
    c.reset_clip();
}

fn draw_landscape_player(c: &mut Canvas, fonts: &Fonts, vp: &VideoPlayer, show_hud: bool, scrub_preview: Option<u32>) {
    c.fill(c.bounds(), BLACK);
    let frame = vp.state.lock().unwrap().frame.clone();
    if let Some(ref f) = frame {
        player::blit_landscape(c, f, Rect::new(0, 74, W, H));
    }
    if show_hud {
        draw_landscape_hud(c, fonts, vp, scrub_preview);
    }
}

fn draw_landscape_hud(c: &mut Canvas, fonts: &Fonts, vp: &VideoPlayer, scrub_preview: Option<u32>) {
    let snap = vp.state.lock().unwrap();
    let is_live = snap.is_live;
    let q = if snap.audio_only {
        "Audio".to_string()
    } else {
        snap.quality_label.clone()
    };
    drop(snap);
    let is_paused = vp.paused.load(std::sync::atomic::Ordering::Relaxed);
    let f = fonts.bold(26.0);

    let exit_r = Rect::new(20, 84, 180, 150);
    c.round_rect_alpha(exit_r, 18.0, BLACK, 0.72);
    f.centered(c, "‹ Portrait", exit_r.x0, exit_r.x1, exit_r.y0 + 42, INK);

    let q_r = Rect::new(530, 84, 700, 150);
    c.round_rect_alpha(q_r, 18.0, BLACK, 0.72);
    f.centered(c, &q, q_r.x0, q_r.x1, q_r.y0 + 42, TEAL);

    let play_r = Rect::new(280, 740, 440, 860);
    c.round_rect_alpha(play_r, 32.0, BLACK, 0.72);
    if is_paused {
        c.triangle(
            [
                [344.0, 774.0],
                [344.0, 826.0],
                [388.0, 800.0],
            ],
            INK,
        );
    } else {
        c.round_rect(Rect::new(340, 774, 354, 826), 4.0, INK);
        c.round_rect(Rect::new(366, 774, 380, 826), 4.0, INK);
    }

    let pos_ms = scrub_preview.unwrap_or_else(|| vp.position_ms.load(std::sync::atomic::Ordering::Relaxed));
    let dur_ms = vp.duration_ms.load(std::sync::atomic::Ordering::Relaxed);
    let bar = Rect::new(40, 1520, 680, 1534);
    c.round_rect_alpha(bar, 7.0, SURFACE_HI, 0.85);
    if is_live {
        c.round_rect(bar, 7.0, CRIMSON);
        c.circle(bar.x1 as f32, 1527.0, 14.0, INK);
        fonts.bold(24.0).centered(c, "LIVE", 0, W, 1574, CRIMSON);
    } else {
        if dur_ms > 0 {
            let pw = ((pos_ms.min(dur_ms) as u64 * bar.width() as u64) / dur_ms as u64) as i32;
            if pw > 0 {
                c.round_rect(Rect::new(bar.x0, bar.y0, bar.x0 + pw, bar.y1), 7.0, CRIMSON);
            }
            c.circle((bar.x0 + pw) as f32, 1527.0, 14.0, INK);
        }
        let ts = format!("{} / {}", fmt_time(pos_ms), fmt_time(dur_ms));
        fonts.medium(24.0).centered(c, &ts, 0, W, 1574, INK);
    }
}

fn wrap_text(face: &violet::Face, text: &str, max_w: i32, max_lines: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let cand = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if face.width(&cand) <= max_w || cur.is_empty() {
            cur = cand;
        } else {
            lines.push(cur);
            if lines.len() + 1 == max_lines {
                cur = word.to_string();
            } else if lines.len() >= max_lines {
                return lines;
            } else {
                cur = word.to_string();
            }
        }
    }
    if !cur.is_empty() && lines.len() < max_lines {
        lines.push(cur);
    }
    if let Some(last) = lines.last_mut() {
        if face.width(last) > max_w {
            *last = face.fit(last, max_w);
        }
    }
    lines
}
