// C shim for the original alispeech wku wakeup engine (libwakeup_sync_api.so).
// Loaded dynamically at runtime so the cross-compiled binary links on devices
// without the original stack present; function signatures follow the original
// firmware and the validated wku_probe on MT8516 C1.
#include <dlfcn.h>
#include <stdint.h>
#include <string.h>

typedef void (*rust_wku_cb_t)(const char* data, int len, int status);

static void* g_lib = NULL;
static void* g_wku = NULL;
static rust_wku_cb_t g_wake_cb = NULL;
static rust_wku_cb_t g_sgp_cb = NULL;
static unsigned char g_ctx[4096];

static void* (*p_wku_new)(const char*, const char*) = NULL;
static int (*p_wku_delete)(void*) = NULL;
static int (*p_wku_start)(void*, const char*, int, void*, void*, void*, void*) = NULL;
static int (*p_wku_feed)(void*, const void*, int, int) = NULL;
static int (*p_wku_stop)(void*) = NULL;
static int (*p_wku_register_vad_sgp)(void*, void*, void*) = NULL;
static int (*p_wku_regist_lowwku)(void*, void*, void*) = NULL;
static int (*p_wku_register_cloudlog)(void*, void*, void*) = NULL;

static int c_wku_cb(void* ctx, const char* data, int len, int status) {
    (void)ctx;
    if (g_wake_cb) g_wake_cb(data, len, status);
    return 0;
}

static int c_sgp_cb(void* ctx, const char* data, int len, int status) {
    (void)ctx;
    if (g_sgp_cb) g_sgp_cb(data, len, status);
    return 0;
}

static int c_vad_cb(void* ctx, const char* data, int len, int status) {
    (void)ctx; (void)data; (void)len; (void)status;
    return 0;
}

static int c_lowwku_cb(void* ctx, const char* data, int len, int status) {
    (void)ctx; (void)data; (void)len; (void)status;
    return 0;
}

static int c_cloudlog_cb(void* ctx, const char* data, int len) {
    (void)ctx; (void)data; (void)len;
    return 0;
}

int wku_shim_start(const char* res_path, const char* init_json, const char* wake_json,
                   rust_wku_cb_t wake_cb, rust_wku_cb_t sgp_cb) {
    if (g_wku) return -2;
    if (!g_lib) {
        g_lib = dlopen("/usr/lib/libwakeup_sync_api.so", RTLD_NOW | RTLD_GLOBAL);
        if (!g_lib) g_lib = dlopen("libwakeup_sync_api.so", RTLD_NOW | RTLD_GLOBAL);
    }
    if (!g_lib) return -3;

    *(void**)(&p_wku_new) = dlsym(g_lib, "wku_new");
    *(void**)(&p_wku_delete) = dlsym(g_lib, "wku_delete");
    *(void**)(&p_wku_start) = dlsym(g_lib, "wku_start");
    *(void**)(&p_wku_feed) = dlsym(g_lib, "wku_feed");
    *(void**)(&p_wku_stop) = dlsym(g_lib, "wku_stop");
    *(void**)(&p_wku_register_vad_sgp) = dlsym(g_lib, "wku_register_vad_sgp");
    *(void**)(&p_wku_regist_lowwku) = dlsym(g_lib, "wku_regist_lowwku");
    *(void**)(&p_wku_register_cloudlog) = dlsym(g_lib, "wku_register_cloudlog");
    if (!p_wku_new || !p_wku_start || !p_wku_feed || !p_wku_stop || !p_wku_delete) return -4;

    g_wake_cb = wake_cb;
    g_sgp_cb = sgp_cb;

    g_wku = p_wku_new(res_path, init_json);
    if (!g_wku) return -5;

    if (p_wku_regist_lowwku) p_wku_regist_lowwku(g_wku, g_ctx, (void*)c_lowwku_cb);
    if (p_wku_register_vad_sgp) p_wku_register_vad_sgp(g_wku, g_ctx, (void*)c_vad_cb);
    if (p_wku_register_cloudlog) p_wku_register_cloudlog(g_wku, g_ctx, (void*)c_cloudlog_cb);

    int rc = p_wku_start(g_wku, wake_json, (int)strlen(wake_json), g_ctx,
                         (void*)c_wku_cb, g_ctx, (void*)c_sgp_cb);
    if (rc != 0) {
        p_wku_delete(g_wku);
        g_wku = NULL;
        return -6;
    }
    return 0;
}

int wku_shim_feed(const short* data, int frames) {
    if (!g_wku || !p_wku_feed) return -1;
    unsigned char meta[20];
    memset(meta, 0, sizeof(meta));
    return p_wku_feed(g_wku, data, frames * 4 * 2, (int)(intptr_t)meta);
}

void wku_shim_stop(void) {
    if (!g_wku) return;
    if (p_wku_stop) p_wku_stop(g_wku);
    if (p_wku_delete) p_wku_delete(g_wku);
    g_wku = NULL;
}
