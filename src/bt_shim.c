// C shim for the original MTK Bluetooth client stack on MT8516 C1.
// The device does not run BlueZ; the original 6627_btservice daemon exposes
// an IPC RPC interface consumed through libmtk_bt_service_client.so.
// Loaded at runtime so the client still starts if the library/service is absent.
#include <dlfcn.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <unistd.h>

static pthread_mutex_t g_lock = PTHREAD_MUTEX_INITIALIZER;
static void* g_lib = NULL;
static int g_initialized = 0;
static int g_on_requested = 0;

static void (*p_service_init)(void) = NULL;
static int (*p_gap_on_off)(uint8_t) = NULL;
static int (*p_set_conn_disc)(uint8_t, uint8_t) = NULL;
static int (*p_gap_btstart)(const char*, int) = NULL;
static int (*p_gap_power)(uint8_t*) = NULL;
static int (*p_gap_mode)(void) = NULL;
static int (*p_gap_set_name)(const char*) = NULL;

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
    *(void**)(&p_gap_mode) = dlsym(h, "a_mtkapi_bt_gap_get_mode");
    *(void**)(&p_gap_set_name) = dlsym(h, "a_mtkapi_bt_gap_set_name");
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

// 0/1=power state, -1=unknown.
// libmtk_bt_service_client.so 的 a_mtkapi_bt_gap_get_power_status wrapper 返回
// RPC 调用状态，真正电源字节是否写回 out 在不同固件上不一致；诊断日志保留
// raw_power_rc/raw_st 两个值，配对流程不再依赖它阻塞。
static int power_is_on_locked(void) {
    if (!p_gap_power) return -1;
    uint8_t st = 0xff;
    int r = p_gap_power(&st);
    if (st <= 1) return st ? 1 : 0;
    if (r == 0 || r == 1) return r;
    return -1;
}

static void log_bt_state_locked(const char* tag) {
    uint8_t st = 0xff;
    int r = p_gap_power ? p_gap_power(&st) : -99;
    int mode = p_gap_mode ? p_gap_mode() : -99;
    fprintf(stderr, "[bt_shim] %s raw_power_rc=%d raw_st=%u mode=%d\n", tag, r, (unsigned)st, mode);
    fflush(stderr);
}

static int wait_power_locked(int want, int timeout_ms) {
    int waited = 0;
    while (waited <= timeout_ms) {
        int st = power_is_on_locked();
        if (st == want) return 0;
        usleep(100000);
        waited += 100;
    }
    return -1;
}

static void set_local_name_locked(const char* name) {
    if (p_gap_set_name) {
        int rn = p_gap_set_name(name);
        fprintf(stderr, "[bt_shim] set_name(\"%s\") rc=%d\n", name, rn);
        fflush(stderr);
    }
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
    log_bt_state_locked("before set_enabled");
    if (on && g_on_requested) { pthread_mutex_unlock(&g_lock); return 0; }
    if (!on && !g_on_requested) { pthread_mutex_unlock(&g_lock); return 0; }
    int r = p_gap_on_off(on ? 1 : 0);
    fprintf(stderr, "[bt_shim] on_off(%d) rc=%d\n", on ? 1 : 0, r);
    fflush(stderr);
    if (r == 0) {
        g_on_requested = on ? 1 : 0;
    }
    if (r == 0 && on) {
        // on_off 内部已经等待 middleware 电源标志；状态查询在本固件可能只返回
        // RPC 状态而不写回电源字节，所以这里轮询仅用于诊断，不能因此判失败。
        int wp = wait_power_locked(1, 1200);
        log_bt_state_locked("after on_off(1)");
        if (wp != 0) usleep(600000);
        set_local_name_locked("方糖");
    }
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
    log_bt_state_locked("before pairing");
    if (power_is_on_locked() != 1) {
        r = p_gap_on_off(1);
        fprintf(stderr, "[bt_shim] pairing on_off(1) rc=%d\n", r);
        fflush(stderr);
        if (r != 0) { pthread_mutex_unlock(&g_lock); return r; }
        g_on_requested = 1;
        // 不在状态查询上提前返回：即使 raw_st 一直读不到 1，也继续切
        // PAIRING/scanmode，靠下面的日志和重试确认真正结果。
        int wp = wait_power_locked(1, 1200);
        log_bt_state_locked("after pairing on_off");
        if (wp != 0) usleep(600000);
    }
    set_local_name_locked("方糖");
    if (p_gap_btstart) {
        int rs = p_gap_btstart("PAIRING", 0);
        fprintf(stderr, "[bt_shim] btstart(PAIRING) rc=%d\n", rs);
        fflush(stderr);
        if (rs != 0) r = rs;
    }
    // 给 middleware 切 PAIRING/WAITING 状态和控制器可发现广播留出时间，
    // scanmode(1,1) 失败时再重试几次，避免异步切换尚未完成就调用。
    usleep(300000);
    int rd = -1;
    for (int i = 0; i < 8; i++) {
        rd = p_set_conn_disc(1, 1);
        fprintf(stderr, "[bt_shim] set_conn_disc(1,1) try=%d rc=%d\n", i, rd);
        fflush(stderr);
        if (rd == 0) break;
        usleep(500000);
    }
    if (rd != 0) r = rd;
    log_bt_state_locked("after pairing");
    pthread_mutex_unlock(&g_lock);
    return r;
}

int bt_shim_query_power(void) {
    pthread_mutex_lock(&g_lock);
    int rc = ensure_init_locked(0);
    int st = (rc == 0) ? power_is_on_locked() : rc;
    pthread_mutex_unlock(&g_lock);
    return st;
}

int bt_shim_query_mode(void) {
    pthread_mutex_lock(&g_lock);
    int rc = ensure_init_locked(0);
    int mode = -1;
    if (rc == 0 && p_gap_mode) {
        mode = p_gap_mode();
    }
    pthread_mutex_unlock(&g_lock);
    return mode;
}

int bt_shim_get_power_status(unsigned char* out) {
    pthread_mutex_lock(&g_lock);
    int rc = ensure_init_locked(0);
    if (rc != 0) { pthread_mutex_unlock(&g_lock); return rc; }
    int st = power_is_on_locked();
    pthread_mutex_unlock(&g_lock);
    if (st < 0) return -12;
    if (out) *out = (unsigned char)st;
    return 0;
}
