#define _GNU_SOURCE
#include <dlfcn.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

extern void sf_on_event(unsigned int epoch, int kind, long long num, const char *message);
extern void acb_on_event(long event, const char *reply);

static void *g_ndl_handle = NULL;
static int (*ndl_init)(const char *appid) = NULL;
static void (*ndl_quit)(void) = NULL;
static int (*ndl_media_load)(const void *info, void (*cb)(int, long long, const char *)) = NULL;
static int (*ndl_media_play)(void) = NULL;
static int (*ndl_media_pause)(void) = NULL;
static int (*ndl_media_unload)(void) = NULL;
static int (*ndl_video_play)(const void *buf, unsigned int size, long long pts) = NULL;

static unsigned int g_epoch = 0;
static int g_loaded = 0;
static int g_playing = 0;

static void ndl_callback(int type, long long num, const char *msg) {
    sf_on_event(g_epoch, type, num, msg ? msg : "");
}

static int ensure_ndl(void) {
    if (g_ndl_handle) return 1;
    g_ndl_handle = dlopen("libndl.so.1", RTLD_NOW | RTLD_GLOBAL);
    if (!g_ndl_handle) g_ndl_handle = dlopen("libndl.so", RTLD_NOW | RTLD_GLOBAL);
    if (!g_ndl_handle) return 0;

    ndl_init = dlsym(g_ndl_handle, "NDL_DirectMediaInit");
    ndl_quit = dlsym(g_ndl_handle, "NDL_DirectMediaQuit");
    ndl_media_load = dlsym(g_ndl_handle, "NDL_DirectMediaLoad");
    ndl_media_play = dlsym(g_ndl_handle, "NDL_DirectMediaPlay");
    ndl_media_pause = dlsym(g_ndl_handle, "NDL_DirectMediaPause");
    ndl_media_unload = dlsym(g_ndl_handle, "NDL_DirectMediaUnload");
    ndl_video_play = dlsym(g_ndl_handle, "NDL_DirectVideoPlay");
    return (ndl_init && ndl_media_load && ndl_video_play) ? 1 : 0;
}

int vp_mode(void) { return 1; }
const char *vp_create_window(void) { return NULL; }
const char *vp_window_id(void) { return ""; }
int vp_place(int sx, int sy, int sw, int sh, int dx, int dy, int dw, int dh) { return 1; }
void vp_destroy_window(void) {}

long acb_create(const char *appid, int playertype) {
    if (ensure_ndl() && appid) ndl_init(appid);
    return 1;
}
void acb_bind(const char *mediaId) {}
int acb_send_atmos(const char *mediaId) { return 1; }
int acb_send_video_data(const char *sourceInfoVerbatim) { return 1; }
void acb_start(long x, long y, long w, long h) {}
void acb_unload(void) {}
void acb_pause(void) { if (ndl_media_pause) ndl_media_pause(); }
void acb_resume(void) { if (ndl_media_play) ndl_media_play(); }

int sf_load(const char *payload, unsigned int epoch) {
    if (!ensure_ndl()) return 0;
    g_epoch = epoch;
    g_loaded = 1;
    if (ndl_media_load) {
        ndl_media_load(payload, ndl_callback);
    }
    sf_on_event(epoch, 0, 0, "{\"loadCompleted\":true}");
    return 1;
}

int sf_ready(void) { return g_loaded; }
int sf_is_load_completed(void) { return g_loaded; }

int sf_play(void) {
    g_playing = 1;
    if (ndl_media_play) ndl_media_play();
    return 1;
}

int sf_pause(void) {
    g_playing = 0;
    if (ndl_media_pause) ndl_media_pause();
    return 1;
}

int sf_flush(void) { return 1; }
int sf_push_eos(void) { return 1; }

void sf_unload(void) {
    g_loaded = 0;
    g_playing = 0;
    if (ndl_media_unload) ndl_media_unload();
    sf_on_event(g_epoch, 23, 0, "");
}

int sf_destroy(void) {
    sf_unload();
    if (ndl_quit) ndl_quit();
    return 1;
}

int sf_set_time_to_decode(long long position_ns) { return 1; }
int sf_send_segment(void) { return 1; }
int sf_set_content_info(long long position_ns) { return 1; }
int sf_feed_abi_is_cow(void) { return 0; }
unsigned int sf_callback_intercepts(void) { return 0; }

char sf_feed(const unsigned char *p, unsigned int size, long long pts, int esData) {
    if (!g_loaded || !ndl_video_play || !p || size == 0) return 'e';
    int rc = ndl_video_play(p, size, pts);
    if (rc == 0) {
        sf_on_event(g_epoch, 0, pts, "");
        return 'O';
    }
    return 'B';
}
int sf_callback_gate_retire(void) { return 1; }
void sf_quarantine(void) {}
int gfn_elog_open(const char *path) { return 1; }
