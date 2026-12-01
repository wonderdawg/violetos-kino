//! Background JPEG thumbnail fetcher + in-memory BGRA cache for i.ytimg.com.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use violet::{Canvas, Rect};

use crate::net;

#[derive(Clone)]
pub struct Thumb {
    pub w: usize,
    pub h: usize,
    pub px: Arc<Vec<u32>>,
}

struct Shared {
    cache: HashMap<String, Option<Thumb>>,
    queue: VecDeque<(String, String)>,
    queued: HashSet<String>,
    version: u64,
}

pub struct ThumbCache {
    shared: Arc<(Mutex<Shared>, Condvar)>,
}

impl ThumbCache {
    pub fn new() -> Self {
        let shared = Arc::new((
            Mutex::new(Shared {
                cache: HashMap::new(),
                queue: VecDeque::new(),
                queued: HashSet::new(),
                version: 0,
            }),
            Condvar::new(),
        ));
        let bg = shared.clone();
        thread::spawn(move || worker_loop(bg));
        Self { shared }
    }

    pub fn version(&self) -> u64 {
        self.shared.0.lock().unwrap().version
    }

    pub fn get_or_request(&self, id: &str, url: &str) -> Option<Thumb> {
        let (lock, cv) = &*self.shared;
        let mut s = lock.lock().unwrap();
        if let Some(entry) = s.cache.get(id) {
            return entry.clone();
        }
        if s.queued.insert(id.to_string()) {
            s.queue.push_back((id.to_string(), url.to_string()));
            cv.notify_one();
        }
        None
    }

    pub fn clear_if_large(&self) {
        let mut s = self.shared.0.lock().unwrap();
        if s.cache.len() > 48 {
            s.cache.clear();
            s.queued.clear();
        }
    }
}

fn worker_loop(shared: Arc<(Mutex<Shared>, Condvar)>) {
    let (lock, cv) = &*shared;
    loop {
        let item = {
            let mut s = lock.lock().unwrap();
            while s.queue.is_empty() {
                s = cv.wait(s).unwrap();
            }
            s.queue.pop_front()
        };
        let Some((id, url)) = item else { continue };
        let thumb = fetch_and_decode(&url);
        let mut s = lock.lock().unwrap();
        s.queued.remove(&id);
        s.cache.insert(id, thumb);
        s.version = s.version.wrapping_add(1);
    }
}

fn fetch_and_decode(url: &str) -> Option<Thumb> {
    let resp = net::get(url, &[("User-Agent", net::WEB_UA)]).ok()?;
    if resp.status != 200 || resp.body.is_empty() {
        return None;
    }
    let mut dec = jpeg_decoder::Decoder::new(&resp.body[..]);
    let raw = dec.decode().ok()?;
    let info = dec.info()?;
    let sw = info.width as usize;
    let sh = info.height as usize;
    if sw == 0 || sh == 0 {
        return None;
    }
    // Scale down cleanly to max 320x180 for fast UI blitting & tiny memory footprint
    let (dw, dh) = if sw > 320 {
        (320, ((sh * 320) / sw).max(1))
    } else {
        (sw, sh)
    };
    let mut px = vec![0xFF00_0000u32; dw * dh];
    let stride = match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => 3,
        jpeg_decoder::PixelFormat::L8 => 1,
        jpeg_decoder::PixelFormat::CMYK32 => 4,
        _ => return None,
    };
    for y in 0..dh {
        let sy = (y * sh) / dh;
        for x in 0..dw {
            let sx = (x * sw) / dw;
            let idx = (sy * sw + sx) * stride;
            let (r, g, b) = if stride == 3 {
                (raw[idx] as u32, raw[idx + 1] as u32, raw[idx + 2] as u32)
            } else if stride == 1 {
                let v = raw[idx] as u32;
                (v, v, v)
            } else {
                let c = raw[idx] as u32;
                let m = raw[idx + 1] as u32;
                let yv = raw[idx + 2] as u32;
                let k = raw[idx + 3] as u32;
                (((255 - c) * (255 - k)) / 255, ((255 - m) * (255 - k)) / 255, ((255 - yv) * (255 - k)) / 255)
            };
            px[y * dw + x] = 0xFF00_0000 | (r << 16) | (g << 8) | b;
        }
    }
    Some(Thumb {
        w: dw,
        h: dh,
        px: Arc::new(px),
    })
}

/// Draw a thumbnail cropped/scaled cleanly into `dst` with rounded corners.
pub fn blit_rounded(c: &mut Canvas, t: &Thumb, dst: Rect, radius: i32) {
    let clip = dst.intersect(c.clip());
    if clip.is_empty() || t.w == 0 || t.h == 0 {
        return;
    }
    let dw = dst.width().max(1);
    let dh = dst.height().max(1);
    let cw = c.w as i32;
    let r = radius.min(dw / 2).min(dh / 2).max(0);

    // Precompute X source indices once
    let mut sx_lut = vec![0usize; dw as usize];
    for x in 0..dw {
        sx_lut[x as usize] = ((x as usize * t.w) / dw as usize).min(t.w - 1);
    }

    for y in clip.y0..clip.y1 {
        let ly = y - dst.y0;
        let sy = ((ly as usize * t.h) / dh as usize).min(t.h - 1);
        let mut inset = 0;
        if r > 0 {
            let dy = ly.min(dh - 1 - ly);
            if dy < r {
                let d = (r - dy) as f32 - 0.5;
                inset = ((r as f32) - ((r * r) as f32 - d * d).max(0.0).sqrt()).round() as i32;
            }
        }
        let x0 = clip.x0.max(dst.x0 + inset);
        let x1 = clip.x1.min(dst.x1 - inset);
        if x1 <= x0 {
            continue;
        }
        let src_row = &t.px[sy * t.w..(sy + 1) * t.w];
        let dst_row = &mut c.px[(y * cw) as usize..((y + 1) * cw) as usize];
        for x in x0..x1 {
            dst_row[x as usize] = src_row[sx_lut[(x - dst.x0) as usize]];
        }
    }
}
