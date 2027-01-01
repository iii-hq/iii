// The system holds this process to the places that its interface names: after this, neither a fault of the compiler nor
// one of the runtime gets it to anything else. It is done once, when the worker is added and before its own code runs,
// and nobody can take it back. Linux only: files and ports with Landlock, and the calls of the system with seccomp.
static char **held_rw; static int held_rw_n; // folders in which the resources keep their files
static void hold_path(const char *p) { held_rw = realloc(held_rw, (size_t)(held_rw_n + 1) * sizeof *held_rw); if (!held_rw) abort(); held_rw[held_rw_n++] = strdup(p); }
void hold_folder(Str p) { char t[4096]; if (p.n >= (int64_t)sizeof t) return; memcpy(t, p.p, (size_t)p.n); t[p.n] = 0; hold_path(t); }
static void hold_file(const char *p) { char *t = strdup(p), *s = strrchr(t, '/'); if (s) s[s == t] = 0; hold_path(s ? t : "."); free(t); }
// What whoever started it allows, a line for each, when it says so: `rw <path>`, `ro <path>`, `net <host> <port>` and
// `listen <address>`. What the resources name counts only as far as it is in there.
static bool given(const char *p, bool writes) {
  if (!hold_to) return true;
  for (const char *l = hold_to, *e; *l; l = *e ? e + 1 : e) {
    e = strchrnul(l, '\n'); if ((strncmp(l, "rw ", 3) && (writes || strncmp(l, "ro ", 3))) || e - l < 4) continue;
    size_t n = (size_t)(e - l) - 3; if (!strncmp(p, l + 3, n) && (!p[n] || p[n] == '/' || (n == 1 && l[3] == '/'))) return true;
  }
  return false;
}
static bool given_port(const char *word, const char *address, int64_t port) {
  if (!hold_to) return true;
  size_t w = strlen(word);
  for (const char *l = hold_to, *e; *l; l = *e ? e + 1 : e) {
    e = strchrnul(l, '\n'); if (strncmp(l, word, w) || l[w] != ' ') continue;
    const char *q = e; while (q > l && q[-1] >= '0' && q[-1] <= '9') q--;
    if (strtol(q, NULL, 10) == port && (!address || ((size_t)(q - 1 - (l + w + 1)) == strlen(address) && !strncasecmp(l + w + 1, address, strlen(address))))) return true;
  }
  return false;
}
#if defined(__linux__)
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <stddef.h>
typedef struct { uint64_t fs, net, scoped; } LandRules;
typedef struct __attribute__((packed)) { uint64_t access; int32_t fd; } LandPath;
typedef struct { uint64_t access, port; } LandPort;
enum { LAND_EXEC = 1, LAND_WRITE = 2, LAND_READ = 4, LAND_LIST = 8, LAND_TRUNCATE = 1 << 14, LAND_IOCTL = 1 << 15, LAND_BIND = 1, LAND_CONNECT = 2 };
static bool land_path(int rules, const char *p, uint64_t access) {
  int fd = open(p, O_PATH | O_CLOEXEC); if (fd < 0) return true; // what is not there can not be opened either
  struct stat st; if (fstat(fd, &st) == 0 && !S_ISDIR(st.st_mode)) access &= LAND_EXEC | LAND_WRITE | LAND_READ | LAND_TRUNCATE | LAND_IOCTL; // the rest is for folders
  LandPath a = {access, fd}; bool ok = syscall(445, rules, 1, &a, 0) == 0; close(fd); return ok;
}
static bool land_port(int rules, int64_t port, uint64_t access) { LandPort a = {access, (uint64_t)port}; return syscall(445, rules, 2, &a, 0) == 0; }
// Each host of a resource: -1 in `port` when it may have any.
static bool hosts_each(bool (*f)(int rules, int64_t port, uint64_t access), int rules, bool *any, bool *sockets) {
  bool ok = true;
  for (int64_t i = 0; i < place_n; i++) if (places[i].said && places[i].kind == IN_HOST) for (Str of = {places[i].at, (int64_t)places[i].n}; of.n;) {
    const char *q = memchr(of.p, ',', (size_t)of.n); Str one = {of.p, q ? q - of.p : of.n}; of.p += one.n; of.n -= one.n; if (q) { of.p++; of.n--; }
    Address a = address_of(one); if (!a.host.n) continue;
    if (*a.host.p == '/') *sockets = true; else if (a.port < 0) *any |= !hold_to; else if (f && given_port("net", NULL, a.port)) ok &= f(rules, a.port, LAND_CONNECT);
  }
  return ok;
}
static const char *land_hold(int64_t engine, bool names, bool any) {
  long abi = syscall(444, NULL, 0, 1); if (abi < 1) return "this system has no Landlock";
  uint64_t all = (1u << 13) - 1; if (abi >= 2) all |= 1 << 13; if (abi >= 3) all |= LAND_TRUNCATE; if (abi >= 5) all |= LAND_IOCTL;
  LandRules r = {.fs = all, .net = abi >= 4 ? LAND_BIND | (any ? 0 : LAND_CONNECT) : 0, .scoped = abi >= 6 ? 3 : 0};
  int rules = (int)syscall(444, &r, abi >= 6 ? 24 : abi >= 4 ? 16 : 8, 0); if (rules < 0) return strerror(errno);
  const uint64_t reads = LAND_READ | LAND_LIST, writes = all & ~(uint64_t)LAND_EXEC & ~(uint64_t)(1 << 6) & ~(uint64_t)(1 << 11); // no devices
  bool ok = true;
  for (int i = 0; i < held_rw_n; i++) if (given(held_rw[i], true)) ok &= land_path(rules, held_rw[i], writes);
  for (int64_t i = 0; i < place_n; i++) {
    Place *p = &places[i]; if (!p->said || !p->n) continue;
    if (p->kind == IN_FOLDER) { if (given(p->at, !p->reads)) ok &= land_path(rules, p->at, p->reads ? reads : writes); }
    else if (*p->at == '/') { char *t = strdup(p->at), *s = strrchr(t, '/'); s[s == t] = 0; ok &= land_path(rules, t, LAND_LIST | LAND_READ | LAND_WRITE | 1 << 10 | 1 << 5); free(t); } // a socket: make it and take it away
    else if (p->kind == IN_PORT && abi >= 4) { Address a = address_of((Str){p->at, (int64_t)p->n}); int64_t at = a.port >= 0 ? a.port : atol(p->at); if (given_port("listen", NULL, at)) ok &= land_port(rules, at, LAND_BIND); }
  }
  if (test_run) { char *b = my_folder(); ok &= land_path(rules, b, writes); free(b); if (abi >= 4) ok &= land_port(rules, 0, LAND_BIND); }
  static const char *const see[] = {"/usr/share/zoneinfo", "/etc/localtime", "/dev/null", "/dev/urandom"};
  for (size_t i = 0; i < sizeof see / sizeof *see; i++) ok &= land_path(rules, see[i], reads);
  // What it takes to find a host by its name, and to speak TLS with it.
  static const char *const far[] = {"/etc/resolv.conf", "/etc/hosts", "/etc/host.conf", "/etc/nsswitch.conf", "/etc/gai.conf", "/etc/services", "/run/systemd/resolve", "/etc/ssl", "/etc/pki", "/etc/ca-certificates", "/etc/crypto-policies", "/usr/share/ca-certificates", "/usr/local/share/ca-certificates", "/usr/lib/ssl", "/lib", "/lib64", "/usr/lib", "/usr/lib64", "/usr/local/lib", "/nix/store", "/etc/ld.so.cache"};
  for (size_t i = 0; names && i < sizeof far / sizeof *far; i++) ok &= land_path(rules, far[i], reads);
  static const char *const by[] = {"TZDIR", "SSL_CERT_FILE", "SSL_CERT_DIR", "III_LIBSSL", "LD_LIBRARY_PATH"};
  for (size_t i = 0; i < sizeof by / sizeof *by; i++) { const char *v = getenv(by[i]); if (v && *v == '/' && (!i || names) && !strchr(v, ':')) ok &= land_path(rules, v, reads); }
  if (r.net & LAND_CONNECT) {
    bool a, s; ok &= hosts_each(land_port, rules, &a, &s); ok &= land_port(rules, engine, LAND_CONNECT); if (names) ok &= land_port(rules, 53, LAND_CONNECT);
  }
  if (!ok) { close(rules); return "a rule of Landlock was refused"; }
  if (syscall(446, rules, 0)) { const char *no = strerror(errno); close(rules); return no; }
  close(rules); return abi < 4 ? "this system is older than Linux 6.7, so it holds only the files and not the ports" : NULL;
}
typedef struct { uint16_t code; uint8_t jt, jf; uint32_t k; } Rule;
typedef struct { unsigned short n; Rule *of; } Rules;
#if defined(__x86_64__)
#define MACHINE 0xc000003eu
#elif defined(__aarch64__)
#define MACHINE 0xc00000b7u
#endif
#if defined(MACHINE)
// What no worker needs: another program, another process, the system itself, and ways around the rules above.
static const int NEVER_CALLED[] = {SYS_execve, SYS_execveat, SYS_ptrace, SYS_process_vm_readv, SYS_process_vm_writev, SYS_kcmp, 438 /* pidfd_getfd */, 434 /* pidfd_open */, SYS_bpf, SYS_perf_event_open, 425, 426, 427 /* io_uring */, SYS_userfaultfd,
  SYS_mount, SYS_umount2, 428, 429, 430, 431, 432, 433, 442 /* mounts of today */, SYS_pivot_root, SYS_chroot, SYS_unshare, SYS_setns, SYS_keyctl, SYS_add_key, SYS_request_key, SYS_init_module, SYS_finit_module, SYS_delete_module, SYS_kexec_load, SYS_reboot,
  SYS_swapon, SYS_swapoff, SYS_sethostname, SYS_setdomainname, SYS_settimeofday, SYS_clock_settime, SYS_adjtimex, SYS_clock_adjtime, SYS_acct, SYS_quotactl, SYS_name_to_handle_at, SYS_open_by_handle_at, SYS_personality, SYS_syslog, SYS_vhangup,
  SYS_setuid, SYS_setgid, SYS_setreuid, SYS_setregid, SYS_setresuid, SYS_setresgid, SYS_setgroups, SYS_setfsuid, SYS_setfsgid, SYS_capset, SYS_mknodat, SYS_fanotify_init, SYS_msgget, SYS_semget, SYS_shmget, SYS_mq_open,
#if defined(__x86_64__)
  SYS_mknod, SYS_modify_ldt, SYS_iopl, SYS_ioperm, SYS_uselib, SYS_ustat, SYS_kexec_file_load,
#endif
};
static const char *calls_hold(bool sockets, bool names) {
  enum { LD = 0x20, EQ = 0x15, GE = 0x35, RET = 0x06, NO = 0x00050000 | EPERM, YES = 0x7fff0000, KILL = (int)0x80000000 };
  static Rule f[256]; int n = 0; const int count = (int)(sizeof NEVER_CALLED / sizeof *NEVER_CALLED);
  f[n++] = (Rule){LD, 0, 0, 4}; f[n++] = (Rule){EQ, 1, 0, MACHINE}; f[n++] = (Rule){RET, 0, 0, (uint32_t)KILL};
  f[n++] = (Rule){LD, 0, 0, 0};
#if defined(__x86_64__)
  f[n++] = (Rule){GE, 0, 1, 0x40000000}; f[n++] = (Rule){RET, 0, 0, NO}; // the numbers of x32
#endif
  for (int i = 0; i < count; i++) { f[n++] = (Rule){EQ, 0, 1, (uint32_t)NEVER_CALLED[i]}; f[n++] = (Rule){RET, 0, 0, NO}; }
  // A thread or a helper, but no world of its own. What `clone3` asks for is not to be seen from here, and libc then takes `clone`.
  f[n++] = (Rule){EQ, 0, 1, 435}; f[n++] = (Rule){RET, 0, 0, 0x00050000 | ENOSYS};
  f[n++] = (Rule){EQ, 0, 3, SYS_clone}; f[n++] = (Rule){LD, 0, 0, 16}; f[n++] = (Rule){0x45 /* any of */, 0, 1, 0x7e020080}; f[n++] = (Rule){RET, 0, 0, NO}; f[n++] = (Rule){LD, 0, 0, 0};
  f[n++] = (Rule){EQ, 1, 0, SYS_socket}; f[n++] = (Rule){RET, 0, 0, YES};
  // Sockets: streams over IPv4 and IPv6, datagrams and the addresses of this machine only to find a host by its name.
  f[n++] = (Rule){LD, 0, 0, 16};
  if (sockets) { f[n++] = (Rule){EQ, 0, 1, AF_UNIX}; f[n++] = (Rule){RET, 0, 0, YES}; }
  if (names) { f[n++] = (Rule){EQ, 0, 1, 16 /* netlink */}; f[n++] = (Rule){RET, 0, 0, YES}; }
  f[n++] = (Rule){EQ, 2, 0, AF_INET}; f[n++] = (Rule){EQ, 1, 0, AF_INET6}; f[n++] = (Rule){RET, 0, 0, NO};
  f[n++] = (Rule){LD, 0, 0, 24}; f[n++] = (Rule){0x54 /* and */, 0, 0, 0xf};
  f[n++] = (Rule){EQ, 0, 1, SOCK_STREAM}; f[n++] = (Rule){RET, 0, 0, YES};
  if (names) { f[n++] = (Rule){EQ, 0, 1, SOCK_DGRAM}; f[n++] = (Rule){RET, 0, 0, YES}; }
  f[n++] = (Rule){RET, 0, 0, NO};
  Rules all = {(unsigned short)n, f}; return syscall(SYS_seccomp, 1, 0, &all) ? strerror(errno) : NULL;
}
#else
static const char *calls_hold(bool sockets, bool names) { (void)sockets; (void)names; return "this machine is not known"; }
#endif
static void hold(const char *url) {
  const char *way = getenv("III_HOLD"); held = true; if (way && !strcmp(way, "off")) return;
  bool hosts = false, any = false, sockets = false; for (int64_t i = 0; i < place_n; i++) { if (!places[i].said) continue; hosts |= places[i].kind == IN_HOST; sockets |= places[i].kind == IN_PORT && *places[i].at == '/'; }
  (void)hosts_each(NULL, 0, &any, &sockets);
  Address e = address_of((Str){url, (int64_t)strlen(url)});
  bool far = !strncmp(url, "wss:", 4), names = hosts || far || test_run; for (int64_t i = 0; i < e.host.n; i++) names |= (e.host.p[i] | 32) >= 'a' && !memchr(e.host.p, ':', (size_t)e.host.n); // the engine is found again by its name
  if (test_run) any = true; // a test gets its ports from the system, and the runtime lets it reach only those
  const char *no = prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) ? strerror(errno) : land_hold(e.port >= 0 ? e.port : far ? 443 : 80, names, any), *two = no && strncmp(no, "this system is older", 20) ? NULL : calls_hold(sockets || test_run, names);
  if (!no) no = two;
  if (!no) return;
  if (way && !strcmp(way, "required")) { fprintf(stderr, "the system does not hold this worker to its places: %s\n", no); exit(1); }
  if (!test_run) fprintf(stderr, "the system does not hold this worker to all of its places: %s\n", no);
}
#else
static void hold(const char *url) { (void)url; held = true; const char *way = getenv("III_HOLD"); if (way && !strcmp(way, "required")) { fprintf(stderr, "this system does not hold a worker to its places\n"); exit(1); } }
#endif
// Each worker of a program that holds several says its places, and the last one closes the door behind all of them.
static int held_parts;
void hold_part(Ctx *c) {
  if (c->err || held) return;
  held_parts++;
  // The others wait for it, but not for long: its settings may come from one of them.
  if (held_parts < parts_n && !(parts[0]->program && !getenv("III_TEST_MESH"))) { for (int i = 0; i < 400 && !held && !c->err; i++) nap(c, 5); return; }
  const char *url = getenv("III_URL"); hold(url && *url ? url : "ws://127.0.0.1:49134");
}
