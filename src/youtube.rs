//! Direct YouTube Innertube API (Search + Progressive itag 18 MP4) + Atom RSS Subscriptions.
use serde_json::{json, Value};
use std::collections::HashSet;

use crate::net;

pub const ANDROID_UA: &str =
    "com.google.android.youtube/20.10.38 (Linux; U; Android 11) gzip";
pub const ANDROID_VR_UA: &str =
    "com.google.android.apps.youtube.vr.oculus/1.43.32 (Linux; U; Android 10) gzip";

#[derive(Clone, Debug)]
pub struct VideoItem {
    pub id: String,
    pub title: String,
    pub channel: String,
    pub duration: String,
    pub views: String,
    pub published: String,
}

impl VideoItem {
    pub fn thumb_url(&self) -> String {
        format!("https://i.ytimg.com/vi/{}/mqdefault.jpg", self.id)
    }

    pub fn meta_line(&self) -> String {
        let mut parts = Vec::new();
        if !self.channel.is_empty() {
            parts.push(self.channel.as_str());
        }
        if !self.views.is_empty() {
            parts.push(self.views.as_str());
        }
        if !self.published.is_empty() {
            parts.push(self.published.as_str());
        }
        parts.join("  ·  ")
    }
}

#[derive(Clone, Debug)]
pub struct ChannelSub {
    pub id: &'static str,
    pub name: &'static str,
    pub handle: &'static str,
}

pub const DEFAULT_CHANNELS: &[ChannelSub] = &[
    ChannelSub { id: "UCSMOQeBJ2RAnuFungnQOxLg", name: "Blender", handle: "@BlenderFoundation" },
    ChannelSub { id: "UCLA_DiR1FfKNvjuUpBHmylQ", name: "NASA", handle: "@NASA" },
    ChannelSub { id: "UCsXVk37bltHxD1rDPwtNM8Q", name: "Kurzgesagt", handle: "@kurzgesagt" },
    ChannelSub { id: "UCHnyfMqiRRG1u-2MsSQLbXA", name: "Veritasium", handle: "@veritasium" },
    ChannelSub { id: "UCBJycsmduvYEL83R_U4JriQ", name: "MKBHD", handle: "@mkbhd" },
];

pub const QUICK_TOPICS: &[&str] = &[
    "Blender Open Movie",
    "Nature 4K",
    "NASA Space",
    "Lofi Beats",
    "Retro Tech",
    "Rust Conf",
];

#[derive(Clone, Debug)]
pub enum StreamKind {
    ProgressiveMp4 { url: String, content_length: u64 },
    HlsLive { manifest_url: String },
}

#[derive(Clone, Debug)]
pub struct ResolvedVideo {
    pub id: String,
    pub title: String,
    pub author: String,
    pub length_secs: u32,
    pub views: String,
    pub ua: String,
    pub stream: StreamKind,
    pub quality_label: String,
    pub is_live: bool,
}

/// Strip emoji & unsupported supplementary glyphs so VioletOS's Go font never draws tofu boxes.
pub fn clean_display_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        let keep = ch.is_ascii()
            || matches!(
                ch,
                '\u{00A0}'..='\u{024F}'
                    | '\u{2013}'..='\u{2026}'
                    | '\u{2039}'..='\u{203A}'
                    | '\u{00AB}'
                    | '\u{00BB}'
                    | '\u{00B7}'
            );
        if !keep {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

/// Live YouTube search via Innertube /youtubei/v1/search.
pub fn search(query: &str) -> Result<Vec<VideoItem>, String> {
    let payload = json!({
        "query": query,
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": "2.20250310.01.00",
                "hl": "en",
                "gl": "US"
            }
        }
    });
    let body = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    let resp = net::post_json(
        "https://www.youtube.com/youtubei/v1/search?prettyPrint=false",
        &[("Content-Type", "application/json"), ("User-Agent", net::WEB_UA)],
        &body,
    )
    .map_err(|e| format!("Search network error: {e}"))?;
    if resp.status != 200 {
        return Err(format!("YouTube search HTTP {}", resp.status));
    }
    let val: Value = serde_json::from_slice(&resp.body).map_err(|_| "Malformed search JSON")?;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    collect_video_renderers(&val, &mut seen, &mut out);
    Ok(out)
}

fn join_runs(v: &Value) -> String {
    if let Some(s) = v.get("simpleText").and_then(|x| x.as_str()) {
        return s.to_string();
    }
    let Some(arr) = v.get("runs").and_then(|x| x.as_array()) else {
        return String::new();
    };
    let mut s = String::new();
    for r in arr {
        if let Some(t) = r.get("text").and_then(|x| x.as_str()) {
            s.push_str(t);
        }
    }
    s
}

fn collect_video_renderers(v: &Value, seen: &mut HashSet<String>, out: &mut Vec<VideoItem>) {
    if out.len() >= 24 {
        return;
    }
    match v {
        Value::Object(map) => {
            if let Some(vr) = map.get("videoRenderer") {
                if let Some(id) = vr.get("videoId").and_then(|x| x.as_str()) {
                    let title = clean_display_text(&join_runs(vr.get("title").unwrap_or(&Value::Null)));
                    let duration = join_runs(vr.get("lengthText").unwrap_or(&Value::Null));
                    if !title.is_empty() && !duration.is_empty() && seen.insert(id.to_string()) {
                        let channel = clean_display_text(&join_runs(vr.get("ownerText").unwrap_or(&Value::Null)));
                        let views = join_runs(
                            vr.get("shortViewCountText")
                                .or_else(|| vr.get("viewCountText"))
                                .unwrap_or(&Value::Null),
                        );
                        let published = join_runs(vr.get("publishedTimeText").unwrap_or(&Value::Null));
                        out.push(VideoItem {
                            id: id.to_string(),
                            title,
                            channel,
                            duration,
                            views,
                            published,
                        });
                    }
                }
            }
            for child in map.values() {
                collect_video_renderers(child, seen, out);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_video_renderers(child, seen, out);
            }
        }
        _ => {}
    }
}

/// Fetch chronological recent uploads from a YouTube channel's public Atom RSS feed.
pub fn fetch_channel_rss(channel_id: &str) -> Result<Vec<VideoItem>, String> {
    let url = format!("https://www.youtube.com/feeds/videos.xml?channel_id={channel_id}");
    let resp = net::get(&url, &[("User-Agent", "VioletOS")]).map_err(|e| format!("RSS error: {e}"))?;
    if resp.status != 200 {
        return Err(format!("RSS HTTP {}", resp.status));
    }
    let xml = resp.text();
    let mut out = Vec::new();
    let mut rest = xml.as_str();
    while let Some(start) = rest.find("<entry>") {
        rest = &rest[start + 7..];
        let Some(end) = rest.find("</entry>") else { break };
        let entry = &rest[..end];
        rest = &rest[end + 8..];

        let id = xml_tag(entry, "yt:videoId").unwrap_or_default();
        let title = clean_display_text(&xml_unescape(&xml_tag(entry, "title").unwrap_or_default()));
        let channel = clean_display_text(&xml_unescape(&xml_tag(entry, "name").unwrap_or_default()));
        let pub_raw = xml_tag(entry, "published").unwrap_or_default();
        let published = if pub_raw.len() >= 10 {
            pub_raw[..10].to_string()
        } else {
            pub_raw
        };
        let views = xml_attr(entry, "media:statistics", "views")
            .and_then(|s| s.parse::<u64>().ok())
            .map(format_views)
            .unwrap_or_default();

        if !id.is_empty() && !title.is_empty() {
            out.push(VideoItem {
                id,
                title,
                channel,
                duration: String::new(),
                views,
                published,
            });
        }
        if out.len() >= 12 {
            break;
        }
    }
    Ok(out)
}

fn xml_tag(s: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let a = s.find(&open)? + open.len();
    let b = s[a..].find(&close)?;
    Some(s[a..a + b].trim().to_string())
}

fn xml_attr(s: &str, tag: &str, attr: &str) -> Option<String> {
    let open = format!("<{tag} ");
    let a = s.find(&open)?;
    let end = s[a..].find('>')?;
    let elem = &s[a..a + end];
    let pat = format!("{attr}=\"");
    let i = elem.find(&pat)? + pat.len();
    let j = elem[i..].find('"')?;
    Some(elem[i..i + j].to_string())
}

fn xml_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
}

pub fn format_views(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M views", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{}K views", n / 1_000)
    } else if n > 0 {
        format!("{n} views")
    } else {
        String::new()
    }
}

/// Resolve a full-length, seekable progressive MP4 stream (`itag 18`, 360p H.264 + AAC).
/// Retries Innertube ANDROID up to 3 times to work around intermittent A/B omission of `formats`,
/// and falls back to ANDROID_VR 1.43.32 if needed.
pub fn resolve_video(video_id: &str) -> Result<ResolvedVideo, String> {
    let mut last_err = String::from("No playable MP4 stream found");
    for attempt in 0..3 {
        let res = resolve_with_client(
            video_id,
            json!({
                "clientName": "ANDROID",
                "clientVersion": "20.10.38",
                "androidSdkVersion": 30,
                "hl": "en",
                "gl": "US"
            }),
            ANDROID_UA,
        );
        match res {
            Ok(v) => return Ok(v),
            Err(e) => {
                violet::log(&format!("kino: resolve attempt {attempt} ({video_id}): {e}"));
                last_err = e;
            }
        }
    }
    resolve_with_client(
        video_id,
        json!({
            "clientName": "ANDROID_VR",
            "clientVersion": "1.43.32",
            "androidSdkVersion": 29,
            "deviceMake": "Oculus",
            "deviceModel": "Quest",
            "osName": "Android",
            "osVersion": "10",
            "hl": "en",
            "gl": "US"
        }),
        ANDROID_VR_UA,
    )
    .map_err(|_| last_err)
}

fn resolve_with_client(video_id: &str, client: Value, ua: &str) -> Result<ResolvedVideo, String> {
    let payload = json!({
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "context": { "client": client }
    });
    let body = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    let resp = net::post_json(
        "https://www.youtube.com/youtubei/v1/player?prettyPrint=false",
        &[("Content-Type", "application/json"), ("User-Agent", ua)],
        &body,
    )
    .map_err(|e| format!("Player request failed: {e}"))?;
    if resp.status != 200 {
        return Err(format!("Innertube HTTP {}", resp.status));
    }
    let val: Value = serde_json::from_slice(&resp.body).map_err(|_| "Malformed player JSON")?;
    let status = val["playabilityStatus"]["status"].as_str().unwrap_or("");
    if status != "OK" {
        let reason = val["playabilityStatus"]["reason"]
            .as_str()
            .unwrap_or("Video unavailable");
        return Err(reason.to_string());
    }

    let vd = &val["videoDetails"];
    let title = clean_display_text(vd["title"].as_str().unwrap_or("Untitled"));
    let author = clean_display_text(vd["author"].as_str().unwrap_or(""));
    let length_secs = vd["lengthSeconds"]
        .as_str()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let is_live = vd["isLive"].as_bool().unwrap_or(false)
        || (vd["isLiveContent"].as_bool().unwrap_or(false) && length_secs == 0);
    let views = vd["viewCount"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .map(format_views)
        .unwrap_or_default();

    let sd = &val["streamingData"];
    let mut chosen: Option<(String, String, u64)> = None;
    if let Some(fmts) = sd["formats"].as_array() {
        for f in fmts {
            let Some(u) = f["url"].as_str() else { continue };
            let itag = f["itag"].as_u64().unwrap_or(0);
            let label = f["qualityLabel"]
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| "360p".into());
            let clen = f["contentLength"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            if itag == 18 || chosen.is_none() {
                chosen = Some((u.to_string(), label, clen));
                if itag == 18 {
                    break;
                }
            }
        }
    }

    if let Some((url, quality_label, content_length)) = chosen {
        return Ok(ResolvedVideo {
            id: video_id.to_string(),
            title,
            author,
            length_secs,
            views,
            ua: ua.to_string(),
            stream: StreamKind::ProgressiveMp4 { url, content_length },
            quality_label,
            is_live: false,
        });
    }

    if let Some(hls) = sd["hlsManifestUrl"].as_str() {
        return Ok(ResolvedVideo {
            id: video_id.to_string(),
            title,
            author,
            length_secs: 0,
            views,
            ua: ua.to_string(),
            stream: StreamKind::HlsLive {
                manifest_url: hls.to_string(),
            },
            quality_label: "LIVE".into(),
            is_live: true,
        });
    }

    if is_live {
        return Err("Live stream unavailable right now".into());
    }
    Err("No playable MP4 or HLS stream available".into())
}
