# Kino for VioletOS

Native 64-bit YouTube video, live broadcast, and chronological RSS client built for **VioletOS** on Moto G Play 2024 (`fogona`). Connects directly to YouTube over HTTPS with zero companion proxy or external server.

## Highlights
- **Full-length seekable H.264 + AAC playback** with tap and drag scrubbing, live paused-frame preview, and instant audio flush
- **Live YouTube broadcasts & chronological RSS feeds** via built-in HLS MPEG-TS streaming and ad-free channel subscriptions
- **Portrait 16:9 dirty-rect player, landscape fullscreen & Audio-Only background mode** tuned for single-core VioletOS hardware

## Building for VioletOS
Place this folder at `build/agent-workspace/apps/kino` inside your VioletOS checkout (with static AArch64 FFmpeg libraries in `build/ffmpeg-aarch64/out`) and run:

```sh
./build kino
```
