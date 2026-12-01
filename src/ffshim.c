#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#ifdef __ARM_NEON
#include <arm_neon.h>
#endif

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/channel_layout.h>
#include <libavutil/log.h>
#include <libavutil/mem.h>
#include <libswresample/swresample.h>

typedef int (*IoReadFn)(void *opaque, uint8_t *buf, int buf_size);
typedef int64_t (*IoSeekFn)(void *opaque, int64_t offset, int whence);

static inline uint8_t clamp_u8(int v) {
    return (uint8_t)(v < 0 ? 0 : (v > 255 ? 255 : v));
}

// Fast single-pass YUV420P -> scaled BGRA (0xAARRGGBB LE) with saturating ARM NEON.
static void yuv420_to_bgra_scaled(const AVFrame *f, uint32_t *dst, int ow, int oh) {
    int sw = f->width;
    int sh = f->height;
    const uint8_t *yp = f->data[0];
    const uint8_t *up = f->data[1];
    const uint8_t *vp = f->data[2];
    int y_stride = f->linesize[0];
    int u_stride = f->linesize[1];
    int v_stride = f->linesize[2];

    if (ow > 1280) ow = 1280;
    int sx_lut[1280];
    int cx_lut[1280];
    int is_1to1_x = (sw == ow);
    if (!is_1to1_x) {
        for (int x = 0; x < ow; x++) {
            int sx = (x * sw) / ow;
            sx_lut[x] = sx;
            cx_lut[x] = sx >> 1;
        }
    }

    int is_bt601 = (f->colorspace == AVCOL_SPC_BT470BG ||
                    f->colorspace == AVCOL_SPC_SMPTE170M ||
                    f->colorspace == AVCOL_SPC_SMPTE240M ||
                    (f->colorspace == AVCOL_SPC_UNSPECIFIED && sh < 600));
    int is_full = (f->color_range == AVCOL_RANGE_JPEG);

    int c_y_off = is_full ? 0 : 16;
    int c_ymul8 = is_full ? 256 : 298;
    int c_rv8   = is_bt601 ? (is_full ? 359 : 409) : (is_full ? 403 : 459);
    int c_gu8   = is_bt601 ? (is_full ?  88 : 100) : (is_full ?  48 :  55);
    int c_gv8   = is_bt601 ? (is_full ? 183 : 208) : (is_full ? 120 : 136);
    int c_bu8   = is_bt601 ? (is_full ? 454 : 516) : (is_full ? 475 : 541);

#ifdef __ARM_NEON
    const int16x8_t v_cy   = vdupq_n_s16((int16_t)c_y_off);
    const int16x8_t v_c128 = vdupq_n_s16(128);
    const int16x8_t v_ymul = vdupq_n_s16((int16_t)((c_ymul8 + 2) >> 2));
    const int16x8_t v_rv   = vdupq_n_s16((int16_t)((c_rv8   + 2) >> 2));
    const int16x8_t v_gu   = vdupq_n_s16((int16_t)((c_gu8   + 2) >> 2));
    const int16x8_t v_gv   = vdupq_n_s16((int16_t)((c_gv8   + 2) >> 2));
    const int16x8_t v_bu   = vdupq_n_s16((int16_t)((c_bu8   + 2) >> 2));
    const int16x8_t v_32   = vdupq_n_s16(32);
    const uint8x8_t v_ff   = vdup_n_u8(255);
#endif

    for (int y = 0; y < oh; y++) {
        int sy = (y * sh) / oh;
        const uint8_t *yrow = yp + sy * y_stride;
        const uint8_t *urow = up + (sy >> 1) * u_stride;
        const uint8_t *vrow = vp + (sy >> 1) * v_stride;
        uint32_t *drow = dst + y * ow;
        int x = 0;
#ifdef __ARM_NEON
        if (is_1to1_x) {
            for (; x + 8 <= ow; x += 8) {
                uint8x8_t y8 = vld1_u8(yrow + x);
                uint8x8_t u4 = vld1_u8(urow + (x >> 1));
                uint8x8_t v4 = vld1_u8(vrow + (x >> 1));
                uint8x8_t u8 = vzip_u8(u4, u4).val[0];
                uint8x8_t v8 = vzip_u8(v4, v4).val[0];

                int16x8_t vy = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(y8)), v_cy);
                int16x8_t vu = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(u8)), v_c128);
                int16x8_t vv = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(v8)), v_c128);

                int16x8_t y64 = vqaddq_s16(v_32, vmulq_s16(vy, v_ymul));
                int16x8_t vr  = vqaddq_s16(y64, vmulq_s16(vv, v_rv));
                int16x8_t vg  = vqsubq_s16(vqsubq_s16(y64, vmulq_s16(vu, v_gu)), vmulq_s16(vv, v_gv));
                int16x8_t vbl = vqaddq_s16(y64, vmulq_s16(vu, v_bu));

                uint8x8x4_t bgra;
                bgra.val[0] = vqshrun_n_s16(vbl, 6);
                bgra.val[1] = vqshrun_n_s16(vg,  6);
                bgra.val[2] = vqshrun_n_s16(vr,  6);
                bgra.val[3] = v_ff;
                vst4_u8((uint8_t *)(drow + x), bgra);
            }
        } else {
            uint8_t yb[8], ub[8], vb[8];
            for (; x + 8 <= ow; x += 8) {
                for (int k = 0; k < 8; k++) {
                    yb[k] = yrow[sx_lut[x + k]];
                    ub[k] = urow[cx_lut[x + k]];
                    vb[k] = vrow[cx_lut[x + k]];
                }
                int16x8_t vy = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(vld1_u8(yb))), v_cy);
                int16x8_t vu = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(vld1_u8(ub))), v_c128);
                int16x8_t vv = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(vld1_u8(vb))), v_c128);

                int16x8_t y64 = vqaddq_s16(v_32, vmulq_s16(vy, v_ymul));
                int16x8_t vr  = vqaddq_s16(y64, vmulq_s16(vv, v_rv));
                int16x8_t vg  = vqsubq_s16(vqsubq_s16(y64, vmulq_s16(vu, v_gu)), vmulq_s16(vv, v_gv));
                int16x8_t vbl = vqaddq_s16(y64, vmulq_s16(vu, v_bu));

                uint8x8x4_t bgra;
                bgra.val[0] = vqshrun_n_s16(vbl, 6);
                bgra.val[1] = vqshrun_n_s16(vg,  6);
                bgra.val[2] = vqshrun_n_s16(vr,  6);
                bgra.val[3] = v_ff;
                vst4_u8((uint8_t *)(drow + x), bgra);
            }
        }
#endif
        for (; x < ow; x++) {
            int sx = is_1to1_x ? x : sx_lut[x];
            int cx = is_1to1_x ? (x >> 1) : cx_lut[x];
            int c = (int)yrow[sx] - c_y_off;
            int d = (int)urow[cx] - 128;
            int e = (int)vrow[cx] - 128;
            int yc = c_ymul8 * c + 128;
            uint8_t r = clamp_u8((yc + c_rv8 * e) >> 8);
            uint8_t g = clamp_u8((yc - c_gu8 * d - c_gv8 * e) >> 8);
            uint8_t b = clamp_u8((yc + c_bu8 * d) >> 8);
            drow[x] = 0xff000000u | ((uint32_t)r << 16) | ((uint32_t)g << 8) | (uint32_t)b;
        }
    }
}

typedef struct {
    AVIOContext *avio;
    AVFormatContext *fmt;
    int v_idx;
    int a_idx;
    AVCodecContext *v_ctx;
    AVCodecContext *a_ctx;
    SwrContext *swr;
    AVPacket *pkt;
    AVFrame *frame;
    int dst_w;
    int dst_h;
    uint32_t *bgra_buf;
    int bgra_cap;
    int16_t *pcm_buf;
    int pcm_cap;
    int flushes_sent;
    int eof_reached;
} FfStream;

void ff_aom_uninit_film_grain_params(void *p) { (void)p; }

void ff_init_once(void) {
    av_log_set_level(AV_LOG_QUIET);
}

FfStream *ff_open_stream(
    void *opaque,
    IoReadFn read_fn,
    IoSeekFn seek_fn,
    int max_w,
    int max_h,
    int threads
) {
    FfStream *s = (FfStream *)calloc(1, sizeof(FfStream));
    if (!s) return NULL;
    s->v_idx = -1;
    s->a_idx = -1;
    s->dst_w = max_w > 1280 ? 1280 : max_w;
    s->dst_h = max_h;

    uint8_t *io_buf = (uint8_t *)av_malloc(65536);
    if (!io_buf) { free(s); return NULL; }
    s->avio = avio_alloc_context(io_buf, 65536, 0, opaque, read_fn, NULL, seek_fn);
    if (!s->avio) { av_free(io_buf); free(s); return NULL; }
    s->avio->seekable = seek_fn ? AVIO_SEEKABLE_NORMAL : 0;

    s->fmt = avformat_alloc_context();
    if (!s->fmt) goto fail;
    s->fmt->pb = s->avio;
    s->fmt->flags |= AVFMT_FLAG_CUSTOM_IO;
    s->fmt->probesize = seek_fn ? 262144 : 524288;
    s->fmt->max_analyze_duration = seek_fn ? 500000 : 1500000;

    if (avformat_open_input(&s->fmt, NULL, NULL, NULL) < 0) goto fail;
    if (avformat_find_stream_info(s->fmt, NULL) < 0) goto fail;

    for (unsigned i = 0; i < s->fmt->nb_streams; i++) {
        AVStream *st = s->fmt->streams[i];
        if (s->v_idx < 0 && st->codecpar->codec_type == AVMEDIA_TYPE_VIDEO) {
            const AVCodec *dec = avcodec_find_decoder(st->codecpar->codec_id);
            if (dec) {
                s->v_ctx = avcodec_alloc_context3(dec);
                if (s->v_ctx && avcodec_parameters_to_context(s->v_ctx, st->codecpar) >= 0) {
                    s->v_ctx->skip_loop_filter = AVDISCARD_ALL;
                    if (threads > 1) {
                        s->v_ctx->thread_count = threads;
                        s->v_ctx->thread_type = FF_THREAD_FRAME | FF_THREAD_SLICE;
                    } else {
                        s->v_ctx->thread_count = 1;
                        s->v_ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
                    }
                    s->v_ctx->flags2 |= AV_CODEC_FLAG2_FAST;
                    if (avcodec_open2(s->v_ctx, dec, NULL) >= 0) {
                        s->v_idx = (int)i;
                    } else {
                        avcodec_free_context(&s->v_ctx);
                    }
                }
            }
        } else if (s->a_idx < 0 && st->codecpar->codec_type == AVMEDIA_TYPE_AUDIO) {
            const AVCodec *dec = avcodec_find_decoder(st->codecpar->codec_id);
            if (dec) {
                s->a_ctx = avcodec_alloc_context3(dec);
                if (s->a_ctx && avcodec_parameters_to_context(s->a_ctx, st->codecpar) >= 0) {
                    if (avcodec_open2(s->a_ctx, dec, NULL) >= 0) {
                        s->a_idx = (int)i;
                    } else {
                        avcodec_free_context(&s->a_ctx);
                    }
                }
            }
        }
    }

    if (s->v_idx < 0 && s->a_idx < 0) goto fail;
    s->pkt = av_packet_alloc();
    s->frame = av_frame_alloc();
    if (!s->pkt || !s->frame) goto fail;
    return s;

fail:
    if (s->frame) av_frame_free(&s->frame);
    if (s->pkt) av_packet_free(&s->pkt);
    if (s->v_ctx) avcodec_free_context(&s->v_ctx);
    if (s->a_ctx) avcodec_free_context(&s->a_ctx);
    if (s->fmt) avformat_close_input(&s->fmt);
    if (s->avio) { av_freep(&s->avio->buffer); avio_context_free(&s->avio); }
    free(s);
    return NULL;
}

int64_t ff_duration_ms(FfStream *s) {
    if (!s || !s->fmt) return 0;
    if (s->fmt->duration != AV_NOPTS_VALUE && s->fmt->duration > 0) {
        return s->fmt->duration / 1000;
    }
    return 0;
}

int ff_video_width(FfStream *s) {
    return (s && s->v_ctx) ? s->v_ctx->width : 0;
}

int ff_video_height(FfStream *s) {
    return (s && s->v_ctx) ? s->v_ctx->height : 0;
}

int ff_seek_ms(FfStream *s, int64_t target_ms) {
    if (!s || !s->fmt) return -1;
    if (target_ms < 0) target_ms = 0;
    int64_t ts_us = target_ms * 1000;
    int ret = av_seek_frame(s->fmt, -1, ts_us, AVSEEK_FLAG_BACKWARD);
    if (ret < 0) {
        ret = avformat_seek_file(s->fmt, -1, 0, ts_us, ts_us + 2000000, 0);
    }
    if (ret >= 0) {
        if (s->v_ctx) avcodec_flush_buffers(s->v_ctx);
        if (s->a_ctx) avcodec_flush_buffers(s->a_ctx);
        s->flushes_sent = 0;
        s->eof_reached = 0;
    }
    return ret;
}

void ff_set_skip_nonref(FfStream *s, int enable) {
    if (!s || !s->v_ctx) return;
    s->v_ctx->skip_frame = enable ? AVDISCARD_NONREF : AVDISCARD_DEFAULT;
}

// Returns:
//   1 = video BGRA frame
//   2 = audio 48kHz s16 stereo PCM chunk
//   3 = skipped video frame (when skip_video_convert != 0 or audio_only != 0)
//   0 = EOF
//  -1 = error
int ff_next_ex(
    FfStream *s,
    const uint8_t **out_ptr,
    int *out_len,
    int *out_w,
    int *out_h,
    int64_t *out_pts_ms,
    int skip_video_convert,
    int audio_only
) {
    if (!s) return -1;
    for (;;) {
        if (!audio_only && s->v_ctx) {
            int ret = avcodec_receive_frame(s->v_ctx, s->frame);
            if (ret == 0) {
                int sw = s->frame->width;
                int sh = s->frame->height;
                if (sw <= 0 || sh <= 0 || !s->frame->data[0] || !s->frame->data[1] || !s->frame->data[2]) {
                    av_frame_unref(s->frame);
                    continue;
                }
                AVRational tb = s->fmt->streams[s->v_idx]->time_base;
                int64_t pts = s->frame->best_effort_timestamp;
                *out_pts_ms = (pts == AV_NOPTS_VALUE) ? 0 : av_rescale_q(pts, tb, (AVRational){1, 1000});
                if (skip_video_convert) {
                    *out_ptr = NULL;
                    *out_len = 0;
                    *out_w = 0;
                    *out_h = 0;
                    av_frame_unref(s->frame);
                    return 3;
                }
                int ow = sw, oh = sh;
                if (ow > s->dst_w) {
                    oh = (oh * s->dst_w) / ow;
                    ow = s->dst_w;
                }
                if (oh > s->dst_h) {
                    ow = (ow * s->dst_h) / oh;
                    oh = s->dst_h;
                }
                ow = (ow & ~1); if (ow < 2) ow = 2;
                oh = (oh & ~1); if (oh < 2) oh = 2;

                int need = ow * oh;
                if (need > s->bgra_cap) {
                    free(s->bgra_buf);
                    s->bgra_buf = (uint32_t *)malloc((size_t)need * 4);
                    s->bgra_cap = s->bgra_buf ? need : 0;
                }
                if (s->bgra_buf) {
                    yuv420_to_bgra_scaled(s->frame, s->bgra_buf, ow, oh);
                    *out_ptr = (const uint8_t *)s->bgra_buf;
                    *out_len = need * 4;
                    *out_w = ow;
                    *out_h = oh;
                    av_frame_unref(s->frame);
                    return 1;
                }
                av_frame_unref(s->frame);
                continue;
            }
        }

        if (s->a_ctx) {
            int ret = avcodec_receive_frame(s->a_ctx, s->frame);
            if (ret == 0) {
                if (!s->swr) {
                    AVChannelLayout out_ch = AV_CHANNEL_LAYOUT_STEREO;
                    if (swr_alloc_set_opts2(
                            &s->swr, &out_ch, AV_SAMPLE_FMT_S16, 48000,
                            &s->frame->ch_layout, (enum AVSampleFormat)s->frame->format,
                            s->frame->sample_rate, 0, NULL) < 0 ||
                        swr_init(s->swr) < 0) {
                        if (s->swr) swr_free(&s->swr);
                        av_frame_unref(s->frame);
                        continue;
                    }
                }
                int max_out = (int)av_rescale_rnd(
                    swr_get_delay(s->swr, s->frame->sample_rate) + s->frame->nb_samples,
                    48000, s->frame->sample_rate, AV_ROUND_UP
                ) + 64;
                int need_samples = max_out * 2;
                if (need_samples > s->pcm_cap) {
                    free(s->pcm_buf);
                    s->pcm_buf = (int16_t *)malloc((size_t)need_samples * sizeof(int16_t));
                    s->pcm_cap = s->pcm_buf ? need_samples : 0;
                }
                if (s->pcm_buf) {
                    uint8_t *out_planes[1] = { (uint8_t *)s->pcm_buf };
                    int got = swr_convert(
                        s->swr, out_planes, max_out,
                        (const uint8_t **)s->frame->extended_data, s->frame->nb_samples
                    );
                    if (got > 0) {
                        AVRational tb = s->fmt->streams[s->a_idx]->time_base;
                        int64_t pts = s->frame->best_effort_timestamp;
                        *out_pts_ms = (pts == AV_NOPTS_VALUE) ? 0 : av_rescale_q(pts, tb, (AVRational){1, 1000});
                        *out_ptr = (const uint8_t *)s->pcm_buf;
                        *out_len = got * 4;
                        *out_w = 0;
                        *out_h = 0;
                        av_frame_unref(s->frame);
                        return 2;
                    }
                }
                av_frame_unref(s->frame);
                continue;
            }
        }

        if (s->flushes_sent) {
            s->eof_reached = 1;
            return 0;
        }
        int r = av_read_frame(s->fmt, s->pkt);
        if (r < 0) {
            s->flushes_sent = 1;
            if (!audio_only && s->v_ctx) avcodec_send_packet(s->v_ctx, NULL);
            if (s->a_ctx) avcodec_send_packet(s->a_ctx, NULL);
            continue;
        }
        if (s->pkt->stream_index == s->v_idx && s->v_ctx && !audio_only) {
            avcodec_send_packet(s->v_ctx, s->pkt);
        } else if (s->pkt->stream_index == s->a_idx && s->a_ctx) {
            avcodec_send_packet(s->a_ctx, s->pkt);
        }
        av_packet_unref(s->pkt);
    }
}

void ff_close(FfStream *s) {
    if (!s) return;
    if (s->swr) swr_free(&s->swr);
    if (s->frame) av_frame_free(&s->frame);
    if (s->pkt) av_packet_free(&s->pkt);
    if (s->v_ctx) avcodec_free_context(&s->v_ctx);
    if (s->a_ctx) avcodec_free_context(&s->a_ctx);
    if (s->fmt) avformat_close_input(&s->fmt);
    if (s->avio) { av_freep(&s->avio->buffer); avio_context_free(&s->avio); }
    free(s->bgra_buf);
    free(s->pcm_buf);
    free(s);
}
