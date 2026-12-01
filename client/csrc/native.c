// SPDX-License-Identifier: AGPL-3.0-only
// The C side of the stream: FFmpeg video decoding, Opus audio decoding, and
// SDL3 for the gamepad and the speakers. Kept in C so that FFmpeg's structs
// and SDL's enums come from their own headers, not from hand-copied layouts.
// Every function is called from Rust (src/stream/native.rs).

#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavutil/frame.h>
#include <libavutil/pixfmt.h>
#include <opus.h>
#include <SDL3/SDL.h>

// --- Video ------------------------------------------------------------------

typedef struct {
    AVCodecContext *ctx;
    AVPacket *pkt;
    AVFrame *frame; // the last picture out
    AVFrame *next;  // receives into here, then swaps with frame
} psn_decoder;

typedef struct {
    const uint8_t *planes[3];
    int strides[3];
    int width;
    int height;
    int full_range;
    // 0 BT.601, 1 BT.709, 2 BT.2020
    int matrix;
} psn_picture;

psn_decoder *psn_decoder_open(int hevc) {
    const AVCodec *codec = avcodec_find_decoder(hevc ? AV_CODEC_ID_HEVC : AV_CODEC_ID_H264);
    if (!codec)
        return NULL;
    psn_decoder *d = calloc(1, sizeof *d);
    if (!d)
        return NULL;
    d->ctx = avcodec_alloc_context3(codec);
    d->pkt = av_packet_alloc();
    d->frame = av_frame_alloc();
    d->next = av_frame_alloc();
    if (!d->ctx || !d->pkt || !d->frame || !d->next)
        goto fail;
    // Slice threads only: frame threading would hold back a frame per
    // thread. Slices (and HEVC wavefronts) of one picture decode in
    // parallel when the stream has them; otherwise this is one thread, and a
    // 1080p frame takes about 5 ms on one core (docs/m0.md, item 7). It runs
    // on its own thread, off chiaki's receive path.
    d->ctx->thread_type = FF_THREAD_SLICE;
    d->ctx->thread_count = 0;
    d->ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    if (avcodec_open2(d->ctx, codec, NULL) < 0)
        goto fail;
    return d;
fail:
    av_frame_free(&d->next);
    av_frame_free(&d->frame);
    av_packet_free(&d->pkt);
    avcodec_free_context(&d->ctx);
    free(d);
    return NULL;
}

void psn_decoder_close(psn_decoder *d) {
    if (!d)
        return;
    av_frame_free(&d->next);
    av_frame_free(&d->frame);
    av_packet_free(&d->pkt);
    avcodec_free_context(&d->ctx);
    free(d);
}

static int matrix_of(const AVFrame *f) {
    switch (f->colorspace) {
    case AVCOL_SPC_BT470BG:
    case AVCOL_SPC_SMPTE170M:
        return 0;
    case AVCOL_SPC_BT2020_NCL:
    case AVCOL_SPC_BT2020_CL:
        return 2;
    default:
        // Unspecified on an HD stream means BT.709.
        return 1;
    }
}

// Feeds one Annex B sample. Returns 1 with `out` filled (valid until the next
// call) when a picture came out, 0 when none did, -2 for a pixel format we
// cannot show, and an AVERROR otherwise.
int psn_decoder_decode(psn_decoder *d, const uint8_t *data, size_t len, psn_picture *out) {
    if (len > INT32_MAX - AV_INPUT_BUFFER_PADDING_SIZE)
        return AVERROR(EINVAL);
    av_packet_unref(d->pkt);
    int err = av_new_packet(d->pkt, (int)len);
    if (err < 0)
        return err;
    memcpy(d->pkt->data, data, len);
    err = avcodec_send_packet(d->ctx, d->pkt);
    if (err < 0 && err != AVERROR(EAGAIN))
        return err;

    int got = 0;
    for (;;) {
        err = avcodec_receive_frame(d->ctx, d->next);
        if (err == AVERROR(EAGAIN) || err == AVERROR_EOF)
            break;
        if (err < 0)
            return err;
        AVFrame *t = d->frame;
        d->frame = d->next;
        d->next = t;
        av_frame_unref(d->next);
        got = 1;
    }
    if (!got)
        return 0;

    const AVFrame *f = d->frame;
    if (f->format != AV_PIX_FMT_YUV420P && f->format != AV_PIX_FMT_YUVJ420P)
        return -2;
    for (int i = 0; i < 3; i++) {
        out->planes[i] = f->data[i];
        out->strides[i] = f->linesize[i];
    }
    out->width = f->width;
    out->height = f->height;
    out->full_range = f->format == AV_PIX_FMT_YUVJ420P || f->color_range == AVCOL_RANGE_JPEG;
    out->matrix = matrix_of(f);
    return 1;
}

// --- Audio decoding ---------------------------------------------------------

OpusDecoder *psn_opus_open(int rate, int channels) {
    int err = 0;
    OpusDecoder *d = opus_decoder_create(rate, channels, &err);
    return err == OPUS_OK ? d : NULL;
}

// Samples per channel decoded into pcm (interleaved), or a negative error.
int psn_opus_decode(OpusDecoder *d, const uint8_t *data, int len, int16_t *pcm, int max_frame) {
    return opus_decode(d, data, len, pcm, max_frame, 0);
}

void psn_opus_close(OpusDecoder *d) {
    if (d)
        opus_decoder_destroy(d);
}

// --- SDL: gamepad and speakers ----------------------------------------------

// Buttons in the order of chiaki's Button::ALL.
static const SDL_GamepadButton BUTTONS[16] = {
    SDL_GAMEPAD_BUTTON_SOUTH,      SDL_GAMEPAD_BUTTON_EAST,           // cross, circle
    SDL_GAMEPAD_BUTTON_WEST,       SDL_GAMEPAD_BUTTON_NORTH,          // square, triangle
    SDL_GAMEPAD_BUTTON_DPAD_LEFT,  SDL_GAMEPAD_BUTTON_DPAD_RIGHT,
    SDL_GAMEPAD_BUTTON_DPAD_UP,    SDL_GAMEPAD_BUTTON_DPAD_DOWN,
    SDL_GAMEPAD_BUTTON_LEFT_SHOULDER, SDL_GAMEPAD_BUTTON_RIGHT_SHOULDER, // L1, R1
    SDL_GAMEPAD_BUTTON_LEFT_STICK, SDL_GAMEPAD_BUTTON_RIGHT_STICK,    // L3, R3
    SDL_GAMEPAD_BUTTON_START,      SDL_GAMEPAD_BUTTON_BACK,           // options, create
    SDL_GAMEPAD_BUTTON_TOUCHPAD,   SDL_GAMEPAD_BUTTON_GUIDE,          // touchpad, PS
};

typedef struct {
    uint32_t buttons; // bit i = BUTTONS[i]
    uint8_t l2, r2;
    int16_t lx, ly, rx, ry;
} psn_pad;

static SDL_Gamepad *pad;

// Returns a bit set: 1 if the gamepad part works, 2 if audio does.
int psn_sdl_init(void) {
    // We are not the main thread and own no window: leave signals to the
    // app, and read the gamepad although no window of SDL's has focus.
    SDL_SetHint(SDL_HINT_NO_SIGNAL_HANDLERS, "1");
    SDL_SetHint(SDL_HINT_JOYSTICK_ALLOW_BACKGROUND_EVENTS, "1");
    SDL_SetHint(SDL_HINT_APP_NAME, "ps-streaming");
    int ok = 0;
    if (SDL_InitSubSystem(SDL_INIT_GAMEPAD))
        ok |= 1;
    if (SDL_InitSubSystem(SDL_INIT_AUDIO))
        ok |= 2;
    return ok;
}

void psn_sdl_quit(void) {
    if (pad) {
        SDL_CloseGamepad(pad);
        pad = NULL;
    }
    SDL_Quit();
}

const char *psn_sdl_error(void) {
    return SDL_GetError();
}

// Waits up to timeout_ms for input, opens the first gamepad if none is open,
// and reads it. Returns 1 with `out` and `name` filled while a gamepad is
// open, 0 without one.
int psn_pad_poll(int timeout_ms, psn_pad *out, char *name, size_t name_len) {
    SDL_Event ev;
    if (SDL_WaitEventTimeout(&ev, timeout_ms)) {
        while (SDL_PollEvent(&ev)) {
        }
    }
    if (pad && !SDL_GamepadConnected(pad)) {
        SDL_CloseGamepad(pad);
        pad = NULL;
    }
    if (!pad) {
        int count = 0;
        SDL_JoystickID *ids = SDL_GetGamepads(&count);
        if (ids && count > 0)
            pad = SDL_OpenGamepad(ids[0]);
        SDL_free(ids);
        if (!pad)
            return 0;
    }
    memset(out, 0, sizeof *out);
    for (int i = 0; i < 16; i++)
        if (SDL_GetGamepadButton(pad, BUTTONS[i]))
            out->buttons |= 1u << i;
    // Triggers run 0..32767.
    out->l2 = (uint8_t)(SDL_GetGamepadAxis(pad, SDL_GAMEPAD_AXIS_LEFT_TRIGGER) >> 7);
    out->r2 = (uint8_t)(SDL_GetGamepadAxis(pad, SDL_GAMEPAD_AXIS_RIGHT_TRIGGER) >> 7);
    out->lx = SDL_GetGamepadAxis(pad, SDL_GAMEPAD_AXIS_LEFTX);
    out->ly = SDL_GetGamepadAxis(pad, SDL_GAMEPAD_AXIS_LEFTY);
    out->rx = SDL_GetGamepadAxis(pad, SDL_GAMEPAD_AXIS_RIGHTX);
    out->ry = SDL_GetGamepadAxis(pad, SDL_GAMEPAD_AXIS_RIGHTY);
    if (name && name_len) {
        const char *n = SDL_GetGamepadName(pad);
        snprintf(name, name_len, "%s", n ? n : "");
    }
    return 1;
}

void psn_pad_rumble(uint8_t left, uint8_t right) {
    if (pad)
        SDL_RumbleGamepad(pad, (Uint16)(left << 8), (Uint16)(right << 8), 5000);
}

SDL_AudioStream *psn_audio_open(int rate, int channels) {
    SDL_AudioSpec spec = {SDL_AUDIO_S16, channels, rate};
    SDL_AudioStream *s =
        SDL_OpenAudioDeviceStream(SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK, &spec, NULL, NULL);
    if (s)
        SDL_ResumeAudioStreamDevice(s);
    return s;
}

// Queues interleaved samples. If more than max_queued bytes are already
// waiting (the device fell behind), drops them first so latency doesn't pile
// up. Returns false on error.
bool psn_audio_put(SDL_AudioStream *s, const int16_t *pcm, int bytes, int max_queued) {
    if (SDL_GetAudioStreamQueued(s) > max_queued)
        SDL_ClearAudioStream(s);
    return SDL_PutAudioStreamData(s, pcm, bytes);
}

void psn_audio_close(SDL_AudioStream *s) {
    if (s)
        SDL_DestroyAudioStream(s);
}
