#define _GNU_SOURCE
#include <arpa/inet.h>
#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>

#define AP_IP "192.168.188.1"
#define OUTDIR "/data/xiaozhi"
#define SCANFILE "/tmp/wifi_scan.txt"
#define SUBMIT_FLAG "/tmp/provision_submitted"
#define PORTAL_PASS "12345678"

static volatile sig_atomic_t g_stop = 0;
static void on_signal(int sig) { (void)sig; g_stop = 1; }

static int read_file(const char *path, char *buf, size_t cap) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    ssize_t n = read(fd, buf, cap - 1);
    close(fd);
    if (n < 0) return -1;
    buf[n] = 0;
    return (int)n;
}

static void write_all(int fd, const char *buf, size_t len) {
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, buf + off, len - off);
        if (n <= 0) break;
        off += (size_t)n;
    }
}

static void html_escape(const char *in, char *out, size_t cap) {
    size_t o = 0;
    for (; *in && o + 8 < cap; in++) {
        unsigned char c = (unsigned char)*in;
        if (c == '&') { memcpy(out + o, "&amp;", 5); o += 5; }
        else if (c == '<') { memcpy(out + o, "&lt;", 4); o += 4; }
        else if (c == '>') { memcpy(out + o, "&gt;", 4); o += 4; }
        else if (c == '"') { memcpy(out + o, "&quot;", 6); o += 6; }
        else if (c == '\'') { memcpy(out + o, "&#39;", 5); o += 5; }
        else if (c >= 32) out[o++] = (char)c;
    }
    out[o] = 0;
}

static int hexval(int c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

static void url_decode(const char *src, size_t slen, char *dst, size_t cap) {
    size_t o = 0;
    for (size_t i = 0; i < slen && o + 1 < cap; i++) {
        unsigned char c = (unsigned char)src[i];
        if (c == '+') dst[o++] = ' ';
        else if (c == '%' && i + 2 < slen) {
            int h = hexval((unsigned char)src[i + 1]);
            int l = hexval((unsigned char)src[i + 2]);
            if (h >= 0 && l >= 0) { dst[o++] = (char)((h << 4) | l); i += 2; }
            else dst[o++] = '%';
        } else dst[o++] = (char)c;
    }
    dst[o] = 0;
}

static int form_get(const char *body, size_t blen, const char *key, char *out, size_t cap) {
    size_t i = 0, klen = strlen(key);
    while (i < blen) {
        size_t end = i;
        while (end < blen && body[end] != '&') end++;
        size_t eq = i;
        while (eq < end && body[eq] != '=') eq++;
        if (eq - i == klen && memcmp(body + i, key, klen) == 0) {
            const char *val = (eq < end) ? body + eq + 1 : "";
            size_t vlen = (eq < end) ? end - (eq + 1) : 0;
            url_decode(val, vlen, out, cap);
            return 1;
        }
        i = end + 1;
    }
    return 0;
}

static int valid_ssid(const char *s) {
    size_t n = strlen(s);
    if (n == 0 || n > 32) return 0;
    for (size_t i = 0; i < n; i++) {
        unsigned char c = (unsigned char)s[i];
        if (c < 32 || c == 127 || c == '\n' || c == '\r') return 0;
    }
    return 1;
}

static int valid_psk(const char *p) {
    size_t n = strlen(p);
    if (n == 0) return 1;
    if (n < 8 || n > 63) return 0;
    for (size_t i = 0; i < n; i++) {
        unsigned char c = (unsigned char)p[i];
        if (c < 32 || c == 127 || c == '\n' || c == '\r') return 0;
    }
    return 1;
}

static int write_file_mode(const char *path, const char *data, mode_t mode) {
    char tmp[256];
    snprintf(tmp, sizeof(tmp), "%s.tmp", path);
    int fd = open(tmp, O_WRONLY | O_CREAT | O_TRUNC, mode);
    if (fd < 0) return -1;
    write_all(fd, data, strlen(data));
    fsync(fd);
    close(fd);
    chmod(tmp, mode);
    return rename(tmp, path);
}

static int save_credentials(const char *ssid, const char *psk) {
    if (write_file_mode(OUTDIR "/wifi_ssid", ssid, 0644) != 0) return -1;
    if (write_file_mode(OUTDIR "/wifi_psk", psk, 0600) != 0) return -1;
    int fd = open(SUBMIT_FLAG, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd >= 0) { write_all(fd, "1\n", 2); close(fd); }
    return 0;
}

static void http_reply(int fd, const char *status, const char *ctype, const char *body) {
    char hdr[512];
    size_t blen = strlen(body);
    int n = snprintf(hdr, sizeof(hdr),
        "HTTP/1.1 %s\r\nContent-Type: %s\r\nContent-Length: %zu\r\n"
        "Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        status, ctype, blen);
    write_all(fd, hdr, (size_t)n);
    write_all(fd, body, blen);
}

static void send_portal_page(int fd) {
    char scan[4096];
    char options[8192];
    options[0] = 0;
    if (read_file(SCANFILE, scan, sizeof(scan)) > 0) {
        char *save = NULL;
        for (char *line = strtok_r(scan, "\n", &save); line; line = strtok_r(NULL, "\n", &save)) {
            size_t l = strlen(line);
            while (l && (line[l-1] == '\r' || line[l-1] == ' ' || line[l-1] == '\t')) line[--l] = 0;
            char *p = line;
            while (*p == ' ' || *p == '\t') p++;
            if (!*p || !valid_ssid(p)) continue;
            char esc[256];
            html_escape(p, esc, sizeof(esc));
            size_t used = strlen(options);
            if (used + 512 >= sizeof(options)) break;
            snprintf(options + used, sizeof(options) - used,
                     "<option value=\"%s\">%s</option>\n", esc, esc);
        }
    }
    if (!options[0]) snprintf(options, sizeof(options), "<option value=\"\">(未扫描到列表，请手动输入)</option>");
    else {
        char with_placeholder[8192];
        snprintf(with_placeholder, sizeof(with_placeholder),
                 "<option value=\"\">请选择附近 WiFi</option>\n%s", options);
        memcpy(options, with_placeholder, sizeof(options));
        options[sizeof(options) - 1] = 0;
    }
    char body[16384];
    snprintf(body, sizeof(body),
        "<!doctype html><html><head><meta charset=\"utf-8\">"
        "<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">"
        "<title>小智方糖 · 热点配网</title>"
        "<style>body{font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;max-width:430px;margin:24px auto;padding:0 16px;color:#222}"
        "h2{font-size:22px}label{display:block;margin:14px 0 6px;font-weight:600}"
        "input,select{width:100%%;box-sizing:border-box;padding:10px;font-size:16px;border:1px solid #bbb;border-radius:8px}"
        "button{margin-top:18px;width:100%%;padding:12px;font-size:16px;border:0;border-radius:8px;background:#1677ff;color:#fff}"
        ".tip{font-size:13px;color:#666;line-height:1.6;margin-top:16px}</style></head><body>"
        "<h2>小智方糖 · WiFi 配网</h2>"
        "<p>当前已连接设备热点 <b>Xiaozhi-Setup</b>（密码 <b>%s</b>）。请选择或输入要连接的 WiFi。</p>"
        "<form method=\"post\" action=\"/connect\">"
        "<label>附近 WiFi</label><select id=\"wifi_select\" name=\"ssid\">%s</select>"
        "<label>SSID（选择上方网络后自动填入，也可手动修改）</label><input id=\"wifi_manual\" name=\"ssid_manual\" maxlength=\"32\" placeholder=\"手机热点或路由器名称\">"
        "<label>WiFi 密码</label><input name=\"password\" type=\"password\" maxlength=\"63\" placeholder=\"开放网络留空\">"
        "<button type=\"submit\">保存并连接</button></form>"
        "<p class=\"tip\">保存后设备会关闭配网热点并切换到所选的 WiFi；请把手机重新连接到该 WiFi，然后按设备提示继续。</p>"
        "<script>document.getElementById('wifi_select').addEventListener('change',function(){if(this.value){document.getElementById('wifi_manual').value=this.value;}});</script>"
        "</body></html>", PORTAL_PASS, options);
    http_reply(fd, "200 OK", "text/html; charset=utf-8", body);
}

static void handle_http(int cfd) {
    struct timeval tv = { 5, 0 };
    setsockopt(cfd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
    char req[8192];
    int total = 0;
    while (total < (int)sizeof(req) - 1) {
        ssize_t n = recv(cfd, req + total, sizeof(req) - 1 - (size_t)total, 0);
        if (n <= 0) break;
        total += (int)n;
        req[total] = 0;
        char *hdr_end = strstr(req, "\r\n\r\n");
        if (hdr_end) {
            long clen = 0;
            char *cl = strcasestr(req, "\r\nContent-Length:");
            if (cl) clen = strtol(cl + 1, NULL, 10);
            int have = (int)(req + total - (hdr_end + 4));
            while (have < clen && total < (int)sizeof(req) - 1) {
                n = recv(cfd, req + total, sizeof(req) - 1 - (size_t)total, 0);
                if (n <= 0) break;
                total += (int)n;
                req[total] = 0;
                have = (int)(req + total - (hdr_end + 4));
            }
            break;
        }
    }
    req[total] = 0;
    char *line_end = strstr(req, "\r\n");
    if (!line_end) { close(cfd); return; }
    char method[16] = {0}, path[256] = {0};
    sscanf(req, "%15s %255s", method, path);

    if (strcmp(method, "POST") == 0 && strcmp(path, "/connect") == 0) {
        char *body = strstr(req, "\r\n\r\n");
        if (body) body += 4; else body = req + total;
        size_t blen = strlen(body);
        char sel[128], manual[128], psk[128];
        sel[0] = manual[0] = psk[0] = 0;
        form_get(body, blen, "ssid", sel, sizeof(sel));
        form_get(body, blen, "ssid_manual", manual, sizeof(manual));
        form_get(body, blen, "password", psk, sizeof(psk));
        char ssid[128];
        if (manual[0]) snprintf(ssid, sizeof(ssid), "%s", manual);
        else snprintf(ssid, sizeof(ssid), "%s", sel);
        if (!valid_ssid(ssid)) {
            http_reply(cfd, "400 Bad Request", "text/html; charset=utf-8",
                "<h3>SSID 无效</h3><p>SSID 不能为空，长度不能超过 32 字节。</p><p><a href=\"/\">返回</a></p>");
        } else if (!valid_psk(psk)) {
            http_reply(cfd, "400 Bad Request", "text/html; charset=utf-8",
                "<h3>密码格式不对</h3><p>WPA 密码需为 8~63 个字符，开放网络请留空。</p><p><a href=\"/\">返回</a></p>");
        } else if (save_credentials(ssid, psk) != 0) {
            http_reply(cfd, "500 Internal Server Error", "text/html; charset=utf-8",
                "<h3>保存失败</h3><p>设备存储写入失败，请重试。</p>");
        } else {
            http_reply(cfd, "200 OK", "text/html; charset=utf-8",
                "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">"
                "<title>已保存</title></head><body style=\"font-family:sans-serif;max-width:430px;margin:24px auto;padding:0 16px\">"
                "<h2>✅ WiFi 已保存</h2><p>设备正在关闭配网热点并连接 WiFi，请稍候。</p>"
                "<p>如果连接失败，设备会自动重新开启配网热点。</p></body></html>");
        }
        close(cfd);
        return;
    }
    send_portal_page(cfd);
    close(cfd);
}

static int open_http(void) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    struct sockaddr_in a;
    memset(&a, 0, sizeof(a));
    a.sin_family = AF_INET;
    a.sin_addr.s_addr = htonl(INADDR_ANY);
    a.sin_port = htons(80);
    if (bind(fd, (struct sockaddr *)&a, sizeof(a)) < 0) { close(fd); return -1; }
    if (listen(fd, 8) < 0) { close(fd); return -1; }
    return fd;
}

static int open_dns(void) {
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) return -1;
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    struct sockaddr_in a;
    memset(&a, 0, sizeof(a));
    a.sin_family = AF_INET;
    a.sin_addr.s_addr = htonl(INADDR_ANY);
    a.sin_port = htons(53);
    if (bind(fd, (struct sockaddr *)&a, sizeof(a)) < 0) { close(fd); return -1; }
    return fd;
}

static void handle_dns(int fd) {
    unsigned char q[512], r[700];
    struct sockaddr_in peer;
    socklen_t plen = sizeof(peer);
    ssize_t n = recvfrom(fd, q, sizeof(q), 0, (struct sockaddr *)&peer, &plen);
    if (n < 12) return;
    int pos = 12;
    while (pos < n && q[pos] != 0) {
        int l = q[pos];
        if (l & 0xc0) { pos += 2; break; }
        pos += 1 + l;
    }
    if (pos + 5 > n) return;
    int q_end = pos + 1 + 4;
    if (q_end > n) return;
    unsigned short qtype = (unsigned short)((q[pos + 1] << 8) | q[pos + 2]);
    memcpy(r, q, (size_t)q_end);
    r[2] = 0x81; r[3] = 0x80;
    r[4] = 0; r[5] = 1;
    r[6] = 0; r[7] = 1;
    int out = q_end;
    if (qtype == 1) {
        static const unsigned char ans[] = {
            0xc0, 0x0c, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x3c,
            0x00, 0x04, 192, 168, 188, 1
        };
        memcpy(r + out, ans, sizeof(ans));
        out += (int)sizeof(ans);
    } else {
        r[6] = 0; r[7] = 0;
    }
    sendto(fd, r, (size_t)out, 0, (struct sockaddr *)&peer, plen);
}

int main(void) {
    signal(SIGTERM, on_signal);
    signal(SIGINT, on_signal);
    signal(SIGPIPE, SIG_IGN);
    mkdir(OUTDIR, 0755);
    int hfd = open_http();
    int dfd = open_dns();
    if (hfd < 0) { perror("bind http :80"); return 1; }
    if (dfd < 0) { perror("bind dns :53"); return 1; }
    fprintf(stderr, "wifi-portal listening on %s:80, dns :53\n", AP_IP);
    fflush(stderr);
    while (!g_stop) {
        fd_set rfds;
        FD_ZERO(&rfds);
        FD_SET(hfd, &rfds);
        FD_SET(dfd, &rfds);
        int maxfd = hfd > dfd ? hfd : dfd;
        struct timeval tv = { 1, 0 };
        int s = select(maxfd + 1, &rfds, NULL, NULL, &tv);
        if (s < 0) { if (errno == EINTR) continue; break; }
        if (s == 0) continue;
        if (FD_ISSET(hfd, &rfds)) {
            struct sockaddr_in ca; socklen_t cl = sizeof(ca);
            int cfd = accept(hfd, (struct sockaddr *)&ca, &cl);
            if (cfd >= 0) { handle_http(cfd); }
        }
        if (FD_ISSET(dfd, &rfds)) handle_dns(dfd);
    }
    close(hfd); close(dfd);
    return 0;
}
