// C shim for the original MTK Bluetooth client stack on MT8516 C1.
// The device does not run BlueZ; the original 6627_btservice daemon exposes
// an IPC RPC interface consumed through libmtk_bt_service_client.so.
// Loaded at runtime so the client still starts if the library/service is absent.
#include <dlfcn.h>
#include <pthread.h>
#include <stdint.h>
#include <unistd.h>

static pthread_mutex_t g_lock = PTHREAD_MUTEX_INITIALIZER;
static void* g_lib = NULL;
static int g_initialized = 0;

static void (*p_service_init)(void) = NULL;
static int (*p_gap_on_off)(uint8_t) = NULL;
static int (*p_set_conn_disc)(uint8_t, uint8_t) = NULL;
static int (*p_gap_btstart)(const char*, int) = NULL;
static int (*p_gap_power)(uint8_t*) = NULL;

static int load_lib_locked(void) {
    if (g_lib) return 0;
    void* h = dlopen("/usr/lib/libmtk_bt_service_client.so", RTLD_NOW | RTLD_GLOBAL);
    if (!h) h = dlopen("libmtk_bt_service_client.so", RTLD_NOW | RTLD_GLOBAL);
    if (!h) return -10;

    *(void**)(&p_service_init) = dlsym(h, "a_mtk_bt_service_init");
    *(void**)(&p_gap_on_off) = dlsym(h, "a_mtkapi_bt_gap_on_off");
    *(void**)(&p_set_conn_disc) = dlsym(h, "a_mtkapi_bt_gap_set_connectable_and_discoverable");
    *(void**)(&p_gap_btstart) = dlsym(h, "a_mtkapi_bt_gap_btstart");
    *(void**)(&p_gap_power) = dlsym(h, "a_mtkapi_bt_gap_get_power_status");
    if (!p_service_init || !p_gap_on_off || !p_set_conn_disc) return -11;

    g_lib = h;
    return 0;
}

static int ensure_init_locked(int wait_ms) {
    int rc = load_lib_locked();
    if (rc != 0) return rc;
    if (!g_initialized) {
        p_service_init();
        if (wait_ms > 0) usleep((useconds_t)wait_ms * 1000);
        g_initialized = 1;
    }
    return 0;
}

// 0/1=power state, -1=unknown
static int power_is_on_locked(void) {
    if (!p_gap_power) return -1;
    uint8_t st = 0xff;
    int r = p_gap_power(&st);
    if (r != 0) return -1;
    return st ? 1 : 0;
}

// Warm up the MTK RPC client in a background thread at startup.
int bt_shim_init(void) {
    pthread_mutex_lock(&g_lock);
    int rc = ensure_init_locked(800);
    pthread_mutex_unlock(&g_lock);
    return rc;
}

int bt_shim_set_enabled(int on) {
    pthread_mutex_lock(&g_lock);
    int rc = ensure_init_locked(0);
    if (rc != 0) { pthread_mutex_unlock(&g_lock); return rc; }
    int st = power_is_on_locked();
    if (on && st == 1) { pthread_mutex_unlock(&g_lock); return 0; }
    if (!on && st == 0) { pthread_mutex_unlock(&g_lock); return 0; }
    int r = p_gap_on_off(on ? 1 : 0);
    pthread_mutex_unlock(&g_lock);
    return r;
}

// Enable Bluetooth if needed, switch the server to PAIRING mode and make the
// adapter connectable + discoverable (same sequence as original GapImpl).
int bt_shim_enter_pairing_mode(void) {
    pthread_mutex_lock(&g_lock);
    int rc = ensure_init_locked(0);
    if (rc != 0) { pthread_mutex_unlock(&g_lock); return rc; }

    int r = 0;
    if (power_is_on_locked() != 1) {
        r = p_gap_on_off(1);
        if (r != 0) { pthread_mutex_unlock(&g_lock); return r; }
        usleep(300000);
    }
    if (p_gap_btstart) {
        int rs = p_gap_btstart("PAIRING", 0);
        if (rs != 0) r = rs;
    }
    usleep(50000);
    int rd = p_set_conn_disc(1, 1);
    if (rd != 0 && r == 0) r = rd;
    pthread_mutex_unlock(&g_lock);
    return r;
}

int bt_shim_get_power_status(unsigned char* out) {
    pthread_mutex_lock(&g_lock);
    int rc = ensure_init_locked(0);
    if (rc != 0) { pthread_mutex_unlock(&g_lock); return rc; }
    if (!out || !p_gap_power) { pthread_mutex_unlock(&g_lock); return -12; }
    int r = p_gap_power(out);
    pthread_mutex_unlock(&g_lock);
    return r;
}
