#define _GNU_SOURCE
#define _DARWIN_C_SOURCE
#if defined(__APPLE__)
#define _XOPEN_SOURCE 600 // for ucontext.h
#endif
#define RT
#include "rt.h"
static uint64_t moment; // moves on whenever something from outside can have been seen
#include <errno.h>
#include <dirent.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <sys/mman.h>
#include <sys/random.h>
#include <sys/file.h>
#include <sys/time.h>
#include <ucontext.h>
#include <dlfcn.h>
#include <arpa/inet.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>
#if defined(__SSE2__)
#include <emmintrin.h>
#elif defined(__ARM_NEON)
#include <arm_neon.h>
#endif
#if defined(__APPLE__) // what it has by another name
#define MSG_NOSIGNAL 0 // SIGPIPE is ignored
#define SOCK_CLOEXEC 0
#define fdatasync fsync
#define CLOCK_MONOTONIC_COARSE CLOCK_MONOTONIC
static ssize_t getrandom(void *p, size_t n, unsigned flags) { (void)flags; return getentropy(p, n) ? -1 : (ssize_t)n; }
#define OS "macos"
#pragma clang section text="__TEXT,iii_rt,regular,pure_instructions"
#else
#define OS "linux"
#pragma clang section text="iii_rt" // its own place in the program: see `in_program`
#endif
Buf scratch, tx;
// Where a failure lands. Clang has its own for x86-64 only; on arm64 this keeps what a function must find as it was.
#if defined(__aarch64__)
enum { LAND = 21 };
__attribute__((returns_twice)) int iii_mark(void **land) __asm__("iii_mark");
_Noreturn void iii_leap(void **land, int one) __asm__("iii_leap");
__asm__(".text\n.globl iii_mark\n.p2align 2\niii_mark:\n stp x19, x20, [x0]\n stp x21, x22, [x0, #16]\n stp x23, x24, [x0, #32]\n stp x25, x26, [x0, #48]\n stp x27, x28, [x0, #64]\n stp x29, x30, [x0, #80]\n"
        " mov x9, sp\n str x9, [x0, #96]\n stp d8, d9, [x0, #104]\n stp d10, d11, [x0, #120]\n stp d12, d13, [x0, #136]\n stp d14, d15, [x0, #152]\n mov w0, #0\n ret\n"
        ".globl iii_leap\niii_leap:\n ldp x19, x20, [x0]\n ldp x21, x22, [x0, #16]\n ldp x23, x24, [x0, #32]\n ldp x25, x26, [x0, #48]\n ldp x27, x28, [x0, #64]\n ldp x29, x30, [x0, #80]\n"
        " ldr x9, [x0, #96]\n mov sp, x9\n ldp d8, d9, [x0, #104]\n ldp d10, d11, [x0, #120]\n ldp d12, d13, [x0, #136]\n ldp d14, d15, [x0, #152]\n mov w0, w1\n ret\n");
#define MARK(l) iii_mark(l)
#define LEAP(l, one) iii_leap(l, one)
#else
enum { LAND = 5 };
#define MARK(l) __builtin_setjmp(l)
#define LEAP(l, one) __builtin_longjmp(l, one)
#endif

int str_cmp(Str a, Str b) {
  int64_t n = a.n < b.n ? a.n : b.n;
  int r = memcmp(a.p, b.p, (size_t)n);
  return r ? r : (a.n > b.n) - (a.n < b.n);
}

// ───────────────────────── regions
// Chunks are small first and then a megabyte; what a region gives back is kept for the next one, up to a limit.
enum { CHUNK = 32 * 1024 - 32, WIDE = 1024 * 1024 - 32, SPARE = 256, SPARE_WIDE = 48 };
static Chunk *spare, *spare_wide; static int spares, spares_wide;
static size_t used_bytes, most_bytes = (size_t)4 << 30; // of all regions: more than that ends the call that asks for it
static void more_memory(size_t n);
static void *map_pages(size_t n) {
  void *p = mmap(NULL, n, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
  if (p == MAP_FAILED) abort();
  return p;
}
void *region_slow(Region *r, size_t n) {
  if (n > CHUNK / 2) { void *p = region_big(r, n, false); r->big->mixed = true; return p; }
  bool wide = r->n >= 16; Chunk *k; r->n++;
  if (wide ? spare_wide != NULL : spare != NULL) { if (wide) { k = spare_wide; spare_wide = k->next; spares_wide--; } else { k = spare; spare = k->next; spares--; } }
  else { size_t cap = wide ? WIDE : CHUNK; more_memory(cap); k = malloc(sizeof(Chunk) + cap); if (!k) abort(); k->cap = cap; }
  k->next = r->chunks; r->chunks = k; r->got += k->cap;
  r->at = k->data + n; r->end = k->data + k->cap;
  return k->data;
}
static void chunk_free(Chunk *k) {
  if (k->cap == CHUNK && spares < SPARE) { k->next = spare; spare = k; spares++; }
  else if (k->cap == WIDE && spares_wide < SPARE_WIDE) { k->next = spare_wide; spare_wide = k; spares_wide++; }
  else { used_bytes -= k->cap; free(k); }
}
// From a megabyte on, memory is pages of its own, large ones where the system has them. The last one given back is kept.
enum { PAGES = 1 << 20, LARGE = 2 << 20 }; static const size_t KEPT = 64u << 20;
static void *kept; static size_t kept_n;
static void big_free(Big *b) {
  if (!b->p) return;
  used_bytes -= b->n;
  if (!b->mapped) free(b->p);
  else if (b->n <= KEPT && b->n > kept_n) { if (kept) munmap(kept, kept_n); kept = b->p; kept_n = b->n; }
  else munmap(b->p, b->n);
  b->p = NULL;
}
void *region_big(Region *r, size_t n, bool zero) {
  more_memory(n);
  Big *b = region_alloc(r, sizeof *b);
  *b = (Big){.next = r->big, .n = n}; r->big = b; r->got += n;
  if (n < PAGES) { b->p = zero ? calloc(1, n) : malloc(n ? n : 1); if (!b->p) abort(); return b->p; }
  b->mapped = true; used_bytes -= n; b->n = n = (n + LARGE - 1) & ~(size_t)(LARGE - 1); used_bytes += n;
  if (kept && kept_n >= n && kept_n <= n * 2) { b->p = kept; used_bytes += kept_n - n; b->n = kept_n; kept = NULL; kept_n = 0; if (zero) memset(b->p, 0, n); return b->p; }
  char *p = map_pages(n + LARGE); size_t off = (LARGE - ((uintptr_t)p & (LARGE - 1))) & (LARGE - 1); // on the border of a large page
  if (off) munmap(p, off);
  if (off < LARGE) munmap(p + off + n, LARGE - off);
#if defined(MADV_HUGEPAGE)
  madvise(p + off, n, MADV_HUGEPAGE);
#endif
  return b->p = p + off;
}
void region_unbig(Region *r, void *p) { for (Big *b = r->big; b; b = b->next) if (b->p == p) { if (!b->mixed) big_free(b); return; } }
void region_back(Region *r, Mark *m) {
  while (r->big != m->big) { Big *b = r->big; r->big = b->next; big_free(b); } // before the chunks: a `Big` is in one
  while (r->chunks != m->chunks) { Chunk *k = r->chunks; r->chunks = k->next; chunk_free(k); }
  *r = *m;
}
void region_cut(Region *r, Mark *m, Region *old) {
  *old = *r; *r = *m;
  r->at = r->end; // the rest of that chunk is in use until the move is over
}
void region_free(Region *old, Mark *m) { region_back(old, m); }
void region_drop(Region *r) { if (r->chunks) region_back(r, &(Mark){0}); else r->got = 0; }

typedef struct { Region r; Region *up; } Step;
void step_end(Ctx *c, Region *up) { while (c->rg != up) { Region *r = c->rg; c->rg = ((Step *)r)->up; region_drop(r); } }
void step(Ctx *c, Region *up) {
  if (c->rg != up && ((Step *)c->rg)->up == up) { region_drop(c->rg); return; } // the same one again
  step_end(c, up); Step *s = region_alloc(up, sizeof *s); *s = (Step){.up = up}; c->rg = &s->r;
}
void step_keep(Ctx *c, Region *up) {
  while (c->rg != up) {
    Region *r = c->rg, *o = ((Step *)r)->up; c->rg = o;
    // In front of what `o` has: a mark in `o` from before has to give these back.
    if (r->chunks) { Chunk *k = r->chunks; while (k->next) k = k->next; k->next = o->chunks; o->chunks = r->chunks; }
    if (r->big) { Big *b = r->big; while (b->next) b = b->next; b->next = o->big; o->big = r->big; }
    o->got += r->got;
    *r = (Region){0};
  }
}

// ───────────────────────── text
void buf_grow(Buf *b, size_t more) {
  size_t cap = b->cap ? b->cap * 2 : 4096;
  while (cap - b->n < more) cap *= 2;
  b->p = realloc(b->p, cap); b->cap = cap;
  if (!b->p) abort();
}
static const char DIGITS[] = "0001020304050607080910111213141516171819202122232425262728293031323334353637383940414243444546474849"
  "5051525354555657585960616263646566676869707172737475767778798081828384858687888990919293949596979899";
void put_int(Buf *b, int64_t v) {
  char t[24]; int i = 24; uint64_t u = v < 0 ? 0 - (uint64_t)v : (uint64_t)v;
  while (u >= 100) { unsigned d = (unsigned)(u % 100) * 2; u /= 100; t[--i] = DIGITS[d + 1]; t[--i] = DIGITS[d]; }
  if (u >= 10) { t[--i] = DIGITS[u * 2 + 1]; t[--i] = DIGITS[u * 2]; } else t[--i] = (char)('0' + u);
  if (v < 0) t[--i] = '-';
  put_raw(b, t + i, (size_t)(24 - i));
}
void put_uint(Buf *b, uint64_t v) { if (v <= INT64_MAX) { put_int(b, (int64_t)v); return; } put_int(b, (int64_t)(v / 10)); put_c(b, (char)('0' + v % 10)); }
Str fixed(Ctx *c, double v, int64_t digits) { char t[400]; if (digits < 0 || digits > 60) digits = 60; int n = snprintf(t, sizeof t, "%.*f", (int)digits, v); return str_of_buf(c, t, (size_t)n); }
static Buf shown;
static void show(void) { for (size_t i = 0; i < shown.n;) { ssize_t k = write(1, shown.p + i, shown.n - i); if (k <= 0) break; i += (size_t)k; } shown.n = 0; }
static void log_line(const char *p, size_t n);
void console(const char *p, size_t n) { log_line(p, n); put_raw(&shown, p, n); if (shown.n > 65536) show(); }
void put_float(Buf *b, double v) {
  if (!isfinite(v)) { put_lit(b, "null"); return; }
  if (v == floor(v) && fabs(v) < 1e15) { put_int(b, (int64_t)v); if (v == 0 && signbit(v)) {} return; }
  char t[40];
  for (int prec = 15; prec <= 17; prec++) { snprintf(t, sizeof t, "%.*g", prec, v); if (strtod(t, NULL) == v) break; }
  put_raw(b, t, strlen(t));
}
#if defined(__ARM_NEON)
static inline uint64_t nibbles(uint8x16_t m) { return vget_lane_u64(vreinterpret_u64_u8(vshrn_n_u16(vreinterpretq_u16_u8(m), 4)), 0); } // four bits for each byte
#endif
void put_str(Buf *b, Str s) {
  buf_need(b, (size_t)s.n + 2);
  b->p[b->n++] = '"';
  const char *p = s.p, *e = s.p + s.n;
  while (p < e) {
    const char *from = p;
#if defined(__ARM_NEON)
    while (e - p >= 16) {
      uint8x16_t v = vld1q_u8((const uint8_t *)p);
      uint64_t k = nibbles(vorrq_u8(vorrq_u8(vceqq_u8(v, vdupq_n_u8('"')), vceqq_u8(v, vdupq_n_u8('\\'))), vcltq_u8(v, vdupq_n_u8(0x20))));
      if (k) { p += __builtin_ctzll(k) >> 2; goto found; }
      p += 16;
    }
#endif
#if defined(__SSE2__)
    while (e - p >= 16) {
      __m128i v = _mm_loadu_si128((const __m128i *)p);
      __m128i m = _mm_or_si128(_mm_or_si128(_mm_cmpeq_epi8(v, _mm_set1_epi8('"')), _mm_cmpeq_epi8(v, _mm_set1_epi8('\\'))),
                               _mm_cmpeq_epi8(_mm_min_epu8(v, _mm_set1_epi8(0x1f)), v));
      int k = _mm_movemask_epi8(m);
      if (k) { p += __builtin_ctz((unsigned)k); goto found; }
      p += 16;
    }
#endif
    while (p < e && *p != '"' && *p != '\\' && (unsigned char)*p >= 0x20) p++;
#if defined(__SSE2__) || defined(__ARM_NEON)
  found:
#endif
    put_raw(b, from, (size_t)(p - from));
    if (p < e) {
      char ch = *p++;
      switch (ch) {
        case '"': put_lit(b, "\\\""); break; case '\\': put_lit(b, "\\\\"); break;
        case '\n': put_lit(b, "\\n"); break; case '\t': put_lit(b, "\\t"); break; case '\r': put_lit(b, "\\r"); break;
        default: { char t[8]; snprintf(t, sizeof t, "\\u%04x", ch); put_raw(b, t, 6); }
      }
    }
  }
  put_c(b, '"');
}
Str str_of_buf(Ctx *c, const char *p, size_t n) { char *q = alloc(c, n); memcpy(q, p, n); return (Str){q, (int64_t)n}; }
// `s = "${s}more"`. A long text gets room after its end, and a text that ends where that room starts grows into it. Another
// text with the same start keeps its length, so it sees nothing of that; when it grows too, it does not end there any more.
void str_add(Ctx *c, Str *s, const char *p, size_t n) {
  Region *r = c->rg; size_t was = (size_t)s->n;
  if (!n) return;
  if (was + n >= 256) {
    const char *end = s->p + was; int k = 0;
    for (Grow *g = r->grow; g && k < 16; g = g->next, k++) if (g->end == end) {
      if ((size_t)(g->room - end) < n) break;
      memcpy(g->end, p, n); g->end += n; s->n += (int64_t)n; return;
    }
    size_t room = (was + n) * 2; char *q = region_alloc(r, room);
    if (was) memcpy(q, s->p, was);
    memcpy(q + was, p, n);
    Grow *g = region_alloc(r, sizeof *g); *g = (Grow){r->grow, q + was + n, q + room}; r->grow = g;
    *s = (Str){q, (int64_t)(was + n)}; return;
  }
  char *q = region_alloc(r, was + n); if (was) memcpy(q, s->p, was); memcpy(q + was, p, n); *s = (Str){q, (int64_t)(was + n)};
}
// The number of parts of a text between a mark, and one part after the other. With an empty mark: its characters.
static int64_t mark_at(Str s, Str by) {
  if (!by.n) { int64_t i = 1; while (i < s.n && ((unsigned char)s.p[i] & 0xC0) == 0x80) i++; return i < s.n ? i : -1; }
  const char *q = s.n >= by.n ? memmem(s.p, (size_t)s.n, by.p, (size_t)by.n) : NULL; return q ? q - s.p : -1;
}
Str str_part(Str *r, Str by) { int64_t k = mark_at(*r, by); Str p = {r->p, k < 0 ? r->n : k}; if (k >= 0) { r->p += k + by.n; r->n -= k + by.n; } return p; }
int64_t str_parts(Str s, Str by) { if (!by.n && !s.n) return 0; int64_t n = 1; for (int64_t k; (k = mark_at(s, by)) >= 0; n++) { s.p += k + by.n; s.n -= k + by.n; } return n; }
Str str_replace(Ctx *c, Str s, Str a, Str b) {
  int64_t n = a.n ? str_parts(s, a) : 1; if (n == 1) return s;
  int64_t size = s.n + (n - 1) * (b.n - a.n); char *q = alloc(c, (size_t)size + 1), *w = q;
  for (int64_t i = 0; i < n; i++) { if (i) { memcpy(w, b.p, (size_t)b.n); w += b.n; } Str p = str_part(&s, a); memcpy(w, p.p, (size_t)p.n); w += p.n; }
  return (Str){q, size};
}
Str str_trim(Str s) { while (s.n && (unsigned char)s.p[0] <= ' ') { s.p++; s.n--; } while (s.n && (unsigned char)s.p[s.n - 1] <= ' ') s.n--; return s; }
bool str_has(Str s, Str w) { return w.n == 0 || (s.n && memmem(s.p, (size_t)s.n, w.p, (size_t)w.n) != NULL); }
bool str_starts(Str s, Str w) { return !w.n || (s.n >= w.n && !memcmp(s.p, w.p, (size_t)w.n)); }
// Where the letter begins that has this byte: half a letter is no text, and nobody takes it over the mesh.
static inline int64_t letter_at(Str s, int64_t i) { for (int k = 0; k < 3 && i > 0 && i < s.n && (s.p[i] & 0xC0) == 0x80; k++) i--; return i; }
/// A text is never cut inside of a letter. Bytes are cut where it says.
Str bytes_slice(Ctx *c, Str s, int64_t a, int64_t b, int line) { if (a < 0 || b < a || b > s.n) iii_trap(c, "slice out of bounds", line); return (Str){s.p + a, b - a}; }
Str str_slice(Ctx *c, Str s, int64_t a, int64_t b, int line) { if (a < 0 || b < a || b > s.n) iii_trap(c, "slice out of bounds", line); a = letter_at(s, a); b = letter_at(s, b); return (Str){s.p + a, b - a}; }
int64_t f_to_i(Ctx *c, double d, int line) { if (!(d >= -9.2233720368547758e18 && d < 9.2233720368547758e18)) iii_trap(c, "number out of range", line); return (int64_t)d; }

// ───────────────────────── text, bytes and numbers that only compute
static int64_t utf8_len(const char *p, const char *e) { // of the character at p, 0 when it is none
  unsigned char a = (unsigned char)*p; if (a < 0x80) return 1;
  int n = a >= 0xC2 && a < 0xE0 ? 2 : (a & 0xF0) == 0xE0 ? 3 : a >= 0xF0 && a < 0xF5 ? 4 : 0;
  if (!n || e - p < n) return 0;
  for (int i = 1; i < n; i++) if (((unsigned char)p[i] & 0xC0) != 0x80) return 0;
  unsigned char b = (unsigned char)p[1];
  return (a == 0xE0 && b < 0xA0) || (a == 0xED && b > 0x9F) || (a == 0xF0 && b < 0x90) || (a == 0xF4 && b > 0x8F) ? 0 : n;
}
bool bytes_text(Ctx *c, Str b, Str *out, int l) { (void)c; (void)l; for (const char *p = b.p, *e = p + b.n; p < e;) { if ((unsigned char)*p < 0x80) { p++; continue; } int64_t n = utf8_len(p, e); if (!n) return false; p += n; } *out = b; return true; }
Str text_bytes(Ctx *c, Str s, int l) { (void)c; (void)l; return s; }
int64_t bytes_at(Ctx *c, Str b, int64_t i, int l) { if ((uint64_t)i >= (uint64_t)b.n) iii_trap(c, "index out of bounds", l); return (unsigned char)b.p[i]; }
Str bytes_of(Ctx *c, const uint8_t *p, int64_t n) { return str_of_buf(c, (const char *)p, (size_t)n); }
Str str_join2(Ctx *c, Str a, Str b, int l) { (void)l; char *q = alloc(c, (size_t)(a.n + b.n)); memcpy(q, a.p, (size_t)a.n); memcpy(q + a.n, b.p, (size_t)b.n); return (Str){q, a.n + b.n}; }
bool str_ends(Ctx *c, Str s, Str w, int l) { (void)c; (void)l; return s.n >= w.n && memcmp(s.p + s.n - w.n, w.p, (size_t)w.n) == 0; }
bool str_find(Ctx *c, Str s, Str w, int64_t *out, int l) { (void)c; (void)l; if (!w.n) { *out = 0; return true; } const char *q = s.n >= w.n ? memmem(s.p, (size_t)s.n, w.p, (size_t)w.n) : NULL; *out = q ? q - s.p : 0; return q; }
bool str_find_last(Ctx *c, Str s, Str w, int64_t *out, int l) { (void)c; (void)l; for (int64_t i = s.n - w.n; i >= 0; i--) if (!memcmp(s.p + i, w.p, (size_t)w.n)) { *out = i; return true; } *out = 0; return false; }
Str str_repeat(Ctx *c, Str s, int64_t n, int l) { if (n <= 0 || !s.n) return S(""); if (n > (1ll << 40) / s.n) iii_trap(c, "a text can not have this length", l); char *q = alloc(c, (size_t)(s.n * n)); for (int64_t i = 0; i < n; i++) memcpy(q + i * s.n, s.p, (size_t)s.n); return (Str){q, s.n * n}; }
int64_t str_chars(Ctx *c, Str s, int l) { (void)c; (void)l; int64_t n = 0; for (int64_t i = 0; i < s.n; i++) n += ((unsigned char)s.p[i] & 0xC0) != 0x80; return n; }
int64_t str_code(Ctx *c, Str s, int l) { // the number of its first character
  if (!s.n) iii_trap(c, "an empty text has no character", l);
  const unsigned char *p = (const unsigned char *)s.p; int64_t n = utf8_len(s.p, s.p + s.n);
  return n == 1 || !n ? p[0] : n == 2 ? (p[0] & 31) << 6 | (p[1] & 63) : n == 3 ? (p[0] & 15) << 12 | (p[1] & 63) << 6 | (p[2] & 63) : (p[0] & 7) << 18 | (p[1] & 63) << 12 | (p[2] & 63) << 6 | (p[3] & 63);
}
static char *utf8(char *o, unsigned u);
Str code_text(Ctx *c, int64_t u, int l) { if (u < 0 || u > 0x10FFFF || (u >= 0xD800 && u < 0xE000)) iii_trap(c, "no character has this number", l); char *o = alloc(c, 4); return (Str){o, utf8(o, (unsigned)u) - o}; }
// Upper and lower case of what most languages write with: Latin, Greek and Cyrillic.
static unsigned case_of(unsigned u, bool up) {
  if (u < 128) return up ? (u >= 'a' && u <= 'z' ? u - 32 : u) : (u >= 'A' && u <= 'Z' ? u + 32 : u);
  if (u >= 0xC0 && u <= 0xFE && u != 0xD7 && u != 0xF7 && u != 0xDF) return up ? (u >= 0xE0 ? u - 32 : u) : (u < 0xE0 ? u + 32 : u);
  if (u == 0xFF && up) return 0x178; if (u == 0x178 && !up) return 0xFF;
  if ((u >= 0x100 && u <= 0x137 && u != 0x130 && u != 0x131) || (u >= 0x14A && u <= 0x177) || (u >= 0x460 && u <= 0x481) || (u >= 0x48A && u <= 0x4BF) || (u >= 0x4D0 && u <= 0x52F) || (u >= 0x1E00 && u <= 0x1E95) || (u >= 0x1EA0 && u <= 0x1EFF)) return up ? u & ~1u : u | 1;
  if ((u >= 0x139 && u <= 0x148) || (u >= 0x179 && u <= 0x17E)) return up ? (u & 1 ? u : u - 1) : (u & 1 ? u + 1 : u);
  if (u >= 0x391 && u <= 0x3A9 && u != 0x3A2) return up ? u : u + 32; if (u >= 0x3B1 && u <= 0x3C9) return up ? (u == 0x3C2 ? 0x3A3 : u - 32) : u;
  if (u >= 0x410 && u <= 0x42F) return up ? u : u + 32; if (u >= 0x430 && u <= 0x44F) return up ? u - 32 : u;
  if (u >= 0x400 && u <= 0x40F) return up ? u : u + 80; if (u >= 0x450 && u <= 0x45F) return up ? u - 80 : u;
  return u;
}
static Str str_cased(Ctx *c, Str s, bool up) {
  bool plain = true; for (int64_t i = 0; i < s.n && plain; i++) plain = (unsigned char)s.p[i] < 128;
  char *q = alloc(c, (size_t)s.n + (plain ? 0 : s.n / 2 + 4)), *o = q;
  if (plain) { for (int64_t i = 0; i < s.n; i++) { char h = s.p[i]; q[i] = up ? (h >= 'a' && h <= 'z' ? h - 32 : h) : (h >= 'A' && h <= 'Z' ? h + 32 : h); } return (Str){q, s.n}; }
  for (const char *p = s.p, *e = p + s.n; p < e;) { int64_t n = utf8_len(p, e); if (!n) { *o++ = *p++; continue; } o = utf8(o, case_of((unsigned)str_code(c, (Str){p, n}, 0), up)); p += n; }
  return (Str){q, o - q};
}
Str str_lower(Ctx *c, Str s) { return str_cased(c, s, false); }
Str str_upper(Ctx *c, Str s) { return str_cased(c, s, true); }

static const char HEX[] = "0123456789abcdef";
Str bytes_hex(Ctx *c, Str b, int l) { (void)l; char *q = alloc(c, (size_t)b.n * 2); for (int64_t i = 0; i < b.n; i++) { unsigned char x = (unsigned char)b.p[i]; q[2 * i] = HEX[x >> 4]; q[2 * i + 1] = HEX[x & 15]; } return (Str){q, b.n * 2}; }
static int hex_of(char h) { return h >= '0' && h <= '9' ? h - '0' : (h | 32) >= 'a' && (h | 32) <= 'f' ? (h | 32) - 'a' + 10 : -1; }
bool hex_bytes(Ctx *c, Str s, Str *out, int l) { (void)l; *out = S(""); if (s.n & 1) return false; char *q = alloc(c, (size_t)s.n / 2); for (int64_t i = 0; i < s.n; i += 2) { int a = hex_of(s.p[i]), b = hex_of(s.p[i + 1]); if (a < 0 || b < 0) return false; q[i / 2] = (char)(a << 4 | b); } *out = (Str){q, s.n / 2}; return true; }
static size_t b64(char *q, Str b, bool url) {
  static const char A[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/", U[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
  const char *t = url ? U : A; const unsigned char *p = (const unsigned char *)b.p; char *o = q; int64_t i = 0;
  for (; i + 3 <= b.n; i += 3) { unsigned v = (unsigned)p[i] << 16 | (unsigned)p[i + 1] << 8 | p[i + 2]; o[0] = t[v >> 18]; o[1] = t[v >> 12 & 63]; o[2] = t[v >> 6 & 63]; o[3] = t[v & 63]; o += 4; }
  if (i < b.n) { bool two = b.n - i == 2; unsigned v = (unsigned)p[i] << 16 | (two ? (unsigned)p[i + 1] << 8 : 0); *o++ = t[v >> 18]; *o++ = t[v >> 12 & 63]; if (two) *o++ = t[v >> 6 & 63]; else if (!url) *o++ = '='; if (!url) *o++ = '='; }
  return (size_t)(o - q);
}
Str bytes_b64(Ctx *c, Str b, int l) { (void)l; char *q = alloc(c, (size_t)(b.n + 2) / 3 * 4); return (Str){q, (int64_t)b64(q, b, false)}; }
Str bytes_b64url(Ctx *c, Str b, int l) { (void)l; char *q = alloc(c, (size_t)(b.n + 2) / 3 * 4); return (Str){q, (int64_t)b64(q, b, true)}; }
static bool unb64(Region *rg, Str s, Str *out) { // both alphabets, with or without `=`
  while (s.n && s.p[s.n - 1] == '=') s.n--;
  char *q = region_alloc(rg, (size_t)s.n * 3 / 4 + 1), *o = q; unsigned v = 0; int bits = 0;
  for (int64_t i = 0; i < s.n; i++) {
    char h = s.p[i]; int d = h >= 'A' && h <= 'Z' ? h - 'A' : h >= 'a' && h <= 'z' ? h - 'a' + 26 : h >= '0' && h <= '9' ? h - '0' + 52 : h == '+' || h == '-' ? 62 : h == '/' || h == '_' ? 63 : -1;
    if (d < 0) return false;
    v = v << 6 | (unsigned)d; bits += 6; if (bits >= 8) { bits -= 8; *o++ = (char)(v >> bits & 255); }
  }
  *out = (Str){q, o - q}; return bits < 6 && !(v & ((1u << bits) - 1));
}
bool b64_bytes(Ctx *c, Str s, Str *out, int l) { (void)l; *out = S(""); return unb64(c->rg, s, out); }
void put_b64(Buf *b, Str v) { buf_need(b, (size_t)(v.n + 2) / 3 * 4 + 2); b->p[b->n++] = '"'; b->n += b64(b->p + b->n, v, false); b->p[b->n++] = '"'; }
bool get_b64(In *in, Str *v) { Str t; return get_str(in, &t) && (unb64(in->rg, t, v) || bad(in, "this is not base64")); }
Str url_text(Ctx *c, Str s, int l) { (void)l; char *q = alloc(c, (size_t)s.n * 3), *o = q; for (int64_t i = 0; i < s.n; i++) { unsigned char h = (unsigned char)s.p[i]; if ((h >= '0' && h <= '9') || ((h | 32) >= 'a' && (h | 32) <= 'z') || h == '-' || h == '_' || h == '.' || h == '~') *o++ = (char)h; else { *o++ = '%'; *o++ = "0123456789ABCDEF"[h >> 4]; *o++ = "0123456789ABCDEF"[h & 15]; } } return (Str){q, o - q}; }
bool url_plain(Ctx *c, Str s, Str *out, int l) { char *q = alloc(c, (size_t)s.n), *o = q; *out = S(""); for (int64_t i = 0; i < s.n; i++) { if (s.p[i] == '%') { int a = i + 2 < s.n ? hex_of(s.p[i + 1]) : -1, b = a < 0 ? -1 : hex_of(s.p[i + 2]); if (b < 0) return false; *o++ = (char)(a << 4 | b); i += 2; } else *o++ = s.p[i] == '+' ? ' ' : s.p[i]; } return bytes_text(c, (Str){q, o - q}, out, l); }

#define ROR(x, n) ((x) >> (n) | (x) << (32 - (n)))
#define ROL(x, n) ((x) << (n) | (x) >> (32 - (n)))
typedef struct { uint32_t h[8]; uint8_t b[64]; uint64_t n; void (*block)(uint32_t *h, const uint8_t *p); } Hash;
static uint32_t be(const uint8_t *p) { return (uint32_t)p[0] << 24 | (uint32_t)p[1] << 16 | (uint32_t)p[2] << 8 | p[3]; }
static void sha256_block(uint32_t *h, const uint8_t *p) {
  static const uint32_t K[] = {0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2};
  uint32_t w[64], s[8]; memcpy(s, h, 32);
  for (int i = 0; i < 16; i++) w[i] = be(p + 4 * i);
  for (int i = 16; i < 64; i++) { uint32_t a = w[i - 15], b = w[i - 2]; w[i] = w[i - 16] + (ROR(a, 7) ^ ROR(a, 18) ^ a >> 3) + w[i - 7] + (ROR(b, 17) ^ ROR(b, 19) ^ b >> 10); }
  for (int i = 0; i < 64; i++) {
    uint32_t t = s[7] + (ROR(s[4], 6) ^ ROR(s[4], 11) ^ ROR(s[4], 25)) + ((s[4] & s[5]) ^ (~s[4] & s[6])) + K[i] + w[i], u = (ROR(s[0], 2) ^ ROR(s[0], 13) ^ ROR(s[0], 22)) + ((s[0] & s[1]) ^ (s[0] & s[2]) ^ (s[1] & s[2]));
    memmove(s + 1, s, 28); s[4] += t; s[0] = t + u;
  }
  for (int i = 0; i < 8; i++) h[i] += s[i];
}
static void sha1_block(uint32_t *h, const uint8_t *p) {
  uint32_t w[80], a = h[0], b = h[1], d = h[3], k = h[2], e = h[4];
  for (int i = 0; i < 16; i++) w[i] = be(p + 4 * i);
  for (int i = 16; i < 80; i++) { uint32_t x = w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]; w[i] = ROL(x, 1); }
  for (int i = 0; i < 80; i++) { uint32_t f = i < 20 ? ((b & k) | (~b & d)) + 0x5A827999 : i < 40 ? (b ^ k ^ d) + 0x6ED9EBA1 : i < 60 ? ((b & k) | (b & d) | (k & d)) + 0x8F1BBCDC : (b ^ k ^ d) + 0xCA62C1D6, t = ROL(a, 5) + f + e + w[i]; e = d; d = k; k = ROL(b, 30); b = a; a = t; }
  h[0] += a; h[1] += b; h[2] += k; h[3] += d; h[4] += e;
}
static void md5_block(uint32_t *h, const uint8_t *p) {
  static const uint8_t R[] = {7, 12, 17, 22, 5, 9, 14, 20, 4, 11, 16, 23, 6, 10, 15, 21}; static uint32_t K[64]; if (!K[0]) for (int i = 0; i < 64; i++) K[i] = (uint32_t)(int64_t)(fabs(sin(i + 1)) * 4294967296.0);
  uint32_t a = h[0], b = h[1], k = h[2], d = h[3], w[16]; for (int i = 0; i < 16; i++) w[i] = __builtin_bswap32(be(p + 4 * i));
  for (int i = 0; i < 64; i++) { int r = i / 16, g = r == 0 ? i : r == 1 ? 5 * i + 1 : r == 2 ? 3 * i + 5 : 7 * i; uint32_t f = (r == 0 ? (b & k) | (~b & d) : r == 1 ? (d & b) | (~d & k) : r == 2 ? b ^ k ^ d : k ^ (b | ~d)) + a + K[i] + w[g & 15]; a = d; d = k; k = b; b += ROL(f, R[r * 4 + (i & 3)]); }
  h[0] += a; h[1] += b; h[2] += k; h[3] += d;
}
static void hash_add(Hash *h, const void *from, size_t n) { const uint8_t *p = from; while (n) { size_t at = h->n & 63, k = 64 - at < n ? 64 - at : n; if (!at && n >= 64) { h->block(h->h, p); k = 64; } else { memcpy(h->b + at, p, k); if (at + k == 64) h->block(h->h, h->b); } h->n += k; p += k; n -= k; } }
static void hash_end(Hash *h, uint8_t *out, int words, bool big) {
  uint64_t bits = h->n * 8; uint8_t end[72] = {0x80}; size_t pad = (h->n & 63) < 56 ? 56 - (h->n & 63) : 120 - (h->n & 63);
  for (int i = 0; i < 8; i++) end[pad + i] = (uint8_t)(bits >> (big ? 56 - 8 * i : 8 * i));
  hash_add(h, end, pad + 8);
  for (int i = 0; i < words * 4; i++) out[i] = (uint8_t)(h->h[i / 4] >> (big ? 24 - 8 * (i & 3) : 8 * (i & 3)));
}
static Hash sha256_new(void) { return (Hash){{0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19}, {0}, 0, sha256_block}; }
Str sha256(Ctx *c, Str s, int l) { (void)l; Hash h = sha256_new(); uint8_t o[32]; hash_add(&h, s.p, (size_t)s.n); hash_end(&h, o, 8, true); return bytes_of(c, o, 32); }
Str sha256_step(Ctx *c, Str state, Str piece, bool end, int l) { // the state is the Hash itself, and the function in it is set anew
  (void)l; Hash h = sha256_new(); if (state.n == (int64_t)sizeof h) { Hash was; memcpy(&was, state.p, sizeof was); was.block = h.block; h = was; }
  hash_add(&h, piece.p, (size_t)piece.n); if (!end) return bytes_of(c, (const uint8_t *)&h, sizeof h);
  uint8_t o[32]; hash_end(&h, o, 8, true); return bytes_of(c, o, 32);
}
Str sha1(Ctx *c, Str s, int l) { (void)l; Hash h = {{0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0}, {0}, 0, sha1_block}; uint8_t o[20]; hash_add(&h, s.p, (size_t)s.n); hash_end(&h, o, 5, true); return bytes_of(c, o, 20); }
Str md5(Ctx *c, Str s, int l) { (void)l; Hash h = {{0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476}, {0}, 0, md5_block}; uint8_t o[16]; hash_add(&h, s.p, (size_t)s.n); hash_end(&h, o, 4, false); return bytes_of(c, o, 16); }
Str hmac256(Ctx *c, Str s, Str key, int l) {
  uint8_t k[64] = {0}, o[32]; if (key.n > 64) key = sha256(c, key, l); memcpy(k, key.p, (size_t)key.n);
  for (int i = 0; i < 64; i++) k[i] ^= 0x36; Hash h = sha256_new(); hash_add(&h, k, 64); hash_add(&h, s.p, (size_t)s.n); hash_end(&h, o, 8, true);
  for (int i = 0; i < 64; i++) k[i] ^= 0x36 ^ 0x5c; h = sha256_new(); hash_add(&h, k, 64); hash_add(&h, o, 32); hash_end(&h, o, 8, true); return bytes_of(c, o, 32);
}
int64_t crc32(Ctx *c, Str s, int l) { (void)c; (void)l; static uint32_t T[256]; if (!T[1]) for (uint32_t i = 0; i < 256; i++) { uint32_t x = i; for (int k = 0; k < 8; k++) x = x & 1 ? x >> 1 ^ 0xEDB88320u : x >> 1; T[i] = x; } uint32_t x = ~0u; for (int64_t i = 0; i < s.n; i++) x = T[(x ^ (unsigned char)s.p[i]) & 255] ^ x >> 8; return (int64_t)(uint32_t)~x; }
bool bytes_same(Ctx *c, Str a, Str b, int l) { (void)c; (void)l; if (a.n != b.n) return false; volatile unsigned char d = 0; for (int64_t i = 0; i < a.n; i++) d |= (unsigned char)(a.p[i] ^ b.p[i]); return !d; } // takes as long for a wrong key as for a right one

#define ONE(name, x) double name(Ctx *c, double v, int l) { (void)c; (void)l; return x; }
ONE(f_floor, floor(v)) ONE(f_ceil, ceil(v)) ONE(f_round, round(v)) ONE(f_trunc, trunc(v)) ONE(f_sin, sin(v)) ONE(f_cos, cos(v)) ONE(f_tan, tan(v)) ONE(f_asin, asin(v)) ONE(f_acos, acos(v)) ONE(f_atan, atan(v)) ONE(f_exp, exp(v)) ONE(f_log, log(v)) ONE(f_log2, log2(v)) ONE(f_log10, log10(v))
double f_pow(Ctx *c, double a, double b, int l) { (void)c; (void)l; return pow(a, b); }
double f_atan2(Ctx *c, double a, double b, int l) { (void)c; (void)l; return atan2(a, b); }
double f_round_to(Ctx *c, double v, int64_t n, int l) { (void)c; (void)l; if (!(fabs(v) < 1e300) || n > 300) return v; char t[400]; snprintf(t, sizeof t, "%.*f", (int)(n < 0 ? 0 : n), v); return strtod(t, NULL); }
bool f_plain(Ctx *c, double v, int l) { (void)c; (void)l; return v - v == 0; }
Str int_base(Ctx *c, int64_t v, int64_t base, int l) { if (base < 2 || base > 36) iii_trap(c, "a base is a number from 2 to 36", l); char t[66], *p = t + 66; uint64_t u = v < 0 ? 0 - (uint64_t)v : (uint64_t)v; do { *--p = "0123456789abcdefghijklmnopqrstuvwxyz"[u % (uint64_t)base]; u /= (uint64_t)base; } while (u); if (v < 0) *--p = '-'; return str_of_buf(c, p, (size_t)(t + 66 - p)); }
bool base_int(Ctx *c, Str s, int64_t base, int64_t *out, int l) { (void)l; *out = 0; if (base < 2 || base > 36) return false; bool minus = s.n && *s.p == '-'; uint64_t u = 0; if (minus) { s.p++; s.n--; } if (!s.n) return false; for (int64_t i = 0; i < s.n; i++) { char h = s.p[i]; int d = h >= '0' && h <= '9' ? h - '0' : (h | 32) >= 'a' && (h | 32) <= 'z' ? (h | 32) - 'a' + 10 : 99; if (d >= base || u > (UINT64_MAX - (uint64_t)d) / (uint64_t)base) return false; u = u * (uint64_t)base + (uint64_t)d; } if (u > (uint64_t)INT64_MAX + minus) return false; *out = (int64_t)(minus ? 0 - u : u); return true; }

// ───────────────────────── exact decimals: a whole number of 38 figures and where its point is
typedef __int128 I128; typedef unsigned __int128 U128;
// The division of 128 bits is a function of the C compiler's own library, which the quick linker does not have.
__attribute__((weak)) U128 __udivmodti4(U128 a, U128 b, U128 *rem) {
  uint64_t ah = (uint64_t)(a >> 64), bh = (uint64_t)(b >> 64), bl = (uint64_t)b;
  if (!ah && !bh) { if (rem) *rem = (uint64_t)a % bl; return (uint64_t)a / bl; }
  if (!bh && bl >> 32 == 0) { uint64_t r = ah % bl, x = r << 32 | (uint64_t)a >> 32, h = x / bl; r = x % bl; x = r << 32 | (uint32_t)a; if (rem) *rem = x % bl; return (U128)(ah / bl) << 64 | (h << 32) + x / bl; }
  if (a < b) { if (rem) *rem = a; return 0; }
  int n = (bh ? __builtin_clzll(bh) : 64 + __builtin_clzll(bl)) - (ah ? __builtin_clzll(ah) : 64 + __builtin_clzll((uint64_t)a));
  U128 q = 0, d = b << n; for (; n >= 0; n--, d >>= 1) { q <<= 1; if (a >= d) { a -= d; q |= 1; } }
  if (rem) *rem = a; return q;
}
__attribute__((weak)) U128 __udivti3(U128 a, U128 b) { return __udivmodti4(a, b, NULL); }
__attribute__((weak)) U128 __umodti3(U128 a, U128 b) { U128 r; __udivmodti4(a, b, &r); return r; }
__attribute__((weak)) I128 __divti3(I128 a, I128 b) { U128 q = __udivmodti4(a < 0 ? 0 - (U128)a : (U128)a, b < 0 ? 0 - (U128)b : (U128)b, NULL); return (a < 0) != (b < 0) ? (I128)(0 - q) : (I128)q; }
__attribute__((weak)) I128 __modti3(I128 a, I128 b) { U128 r; __udivmodti4(a < 0 ? 0 - (U128)a : (U128)a, b < 0 ? 0 - (U128)b : (U128)b, &r); return a < 0 ? (I128)(0 - r) : (I128)r; }
#define DEC_MAX (((U128)0x4b3b4ca85a86c47aull << 64 | 0x098a223fffffffffull)) // 10^38 - 1
static inline I128 dec_m(Dec d) { return (I128)((U128)(uint64_t)d.hi << 64 | d.lo); }
static inline U128 mag(I128 v) { return v < 0 ? 0 - (U128)v : (U128)v; }
static Dec dec_new(I128 m, int64_t s) { return (Dec){(uint64_t)(U128)m, (int64_t)((U128)m >> 64), s}; }
static U128 ten(int64_t n) { U128 v = 1; while (n-- > 0) v *= 10; return v; }
static _Noreturn void dec_far(Ctx *c, int l) { iii_trap(c, "a decimal has 38 figures at most", l); }
static U128 half_even(U128 m, int64_t cut) { // without its last `cut` figures
  if (cut <= 0) return m; if (cut > 38) return 0;
  U128 t = ten(cut), q = m / t, r = m % t, h = t / 2; return q + (r > h || (r == h && (q & 1)));
}
static bool up10(U128 *m, int64_t n) { while (n > 0) { int64_t k = n > 18 ? 18 : n; U128 t = ten(k); if (*m > DEC_MAX / t) return false; *m *= t; n -= k; } return true; }
static void level(Dec *a, Dec *b, U128 *x, U128 *y, int64_t *s, Ctx *c, int l) { // both with one scale; what has no place is rounded
  *x = mag(dec_m(*a)); *y = mag(dec_m(*b)); *s = a->scale > b->scale ? a->scale : b->scale;
  U128 p = *x, q = *y; if (up10(&p, *s - a->scale) && up10(&q, *s - b->scale)) { *x = p; *y = q; return; }
  U128 *w = a->scale < b->scale ? x : y, *o = w == x ? y : x; int64_t have = a->scale < b->scale ? a->scale : b->scale, n = 0; (void)c; (void)l;
  while (n < *s - have && *w <= DEC_MAX / 100) { *w *= 10; n++; } *o = half_even(*o, *s - have - n); *s = have + n;
}
Dec dec_add(Ctx *c, Dec a, Dec b, int l) { U128 x, y; int64_t s; level(&a, &b, &x, &y, &s, c, l); I128 r = (a.hi < 0 ? -(I128)x : (I128)x) + (b.hi < 0 ? -(I128)y : (I128)y); if (mag(r) > DEC_MAX) { if (!s) dec_far(c, l); U128 m = half_even(mag(r), 1); r = r < 0 ? -(I128)m : (I128)m; s--; } return dec_new(r, s); }
Dec dec_neg(Ctx *c, Dec a, int l) { (void)c; (void)l; return dec_new(-dec_m(a), a.scale); }
Dec dec_sub(Ctx *c, Dec a, Dec b, int l) { return dec_add(c, a, dec_neg(c, b, l), l); }
static void mul256(U128 a, U128 b, U128 *hi, U128 *lo) { U128 al = (uint64_t)a, ah = a >> 64, bl = (uint64_t)b, bh = b >> 64, p = al * bl, q = ah * bl, r = al * bh, m = (p >> 64) + (uint64_t)q + (uint64_t)r; *lo = m << 64 | (uint64_t)p; *hi = ah * bh + (q >> 64) + (r >> 64) + (m >> 64); }
static U128 div256(U128 hi, U128 lo, U128 d, U128 *rem) { // hi < d, d < 2^127
  U128 r = hi, q = 0; for (int i = 127; i >= 0; i--) { r = r << 1 | (lo >> i & 1); q <<= 1; if (r >= d) { r -= d; q |= 1; } } *rem = r; return q;
}
Dec dec_mul(Ctx *c, Dec a, Dec b, int l) {
  U128 hi, lo, r; mul256(mag(dec_m(a)), mag(dec_m(b)), &hi, &lo); int64_t s = a.scale + b.scale; bool minus = (a.hi < 0) != (b.hi < 0);
  if (!hi && lo <= DEC_MAX) { if (s > 38) { lo = half_even(lo, s - 38); s = 38; } return dec_new(minus ? -(I128)lo : (I128)lo, s); }
  // The figures that have no place go: once, so that it is rounded once.
  int64_t cut = 1; while (cut < 38 && (hi >= ten(cut) || (div256(hi, lo, ten(cut), &r)) > DEC_MAX)) cut++;
  if (s - cut > 38) cut = s - 38; if (cut > s || cut > 38) dec_far(c, l);
  U128 t = ten(cut); if (hi >= t) dec_far(c, l);
  U128 q = div256(hi, lo, t, &r); q += r > t / 2 || (r == t / 2 && (q & 1)); if (q > DEC_MAX) dec_far(c, l);
  return dec_new(minus ? -(I128)q : (I128)q, s - cut);
}
static Dec dec_short(Dec d, int64_t least) { I128 m = dec_m(d); while (d.scale > least && m % 10 == 0) { m /= 10; d.scale--; } return dec_new(m, d.scale); }
Dec dec_div(Ctx *c, Dec a, Dec b, int l) { // 28 figures after the first, or all there are
  U128 y = mag(dec_m(b)), x = mag(dec_m(a)), hi, lo, r, q; if (!y) iii_trap(c, "division", l);
  int64_t s = a.scale - b.scale, want = 0; while (want < 38) { U128 t = x; bool big = !up10(&t, want) || t / y >= ten(27); if (big) break; want++; }
  mul256(x, ten(want), &hi, &lo); s += want; if (hi >= y) dec_far(c, l);
  q = div256(hi, lo, y, &r); q += r > y - r || (r == y - r && (q & 1));
  while (s < 0) { if (q > DEC_MAX / 10) dec_far(c, l); q *= 10; s++; } if (s > 38) { q = half_even(q, s - 38); s = 38; } if (q > DEC_MAX) dec_far(c, l);
  int64_t least = a.scale > b.scale ? a.scale - b.scale : 0;
  return dec_short(dec_new((a.hi < 0) != (b.hi < 0) ? -(I128)q : (I128)q, s), least);
}
int dec_cmp(Dec a, Dec b) {
  I128 m = dec_m(a), n = dec_m(b); if ((m < 0) != (n < 0) || !m || !n) return (m > n) - (m < n);
  U128 x = mag(m), y = mag(n); int64_t d = a.scale - b.scale; int r;
  if (d >= 0) r = up10(&y, d) ? (x > y) - (x < y) : -1; else r = up10(&x, -d) ? (x > y) - (x < y) : 1;
  return m < 0 ? -r : r;
}
Dec dec_round(Ctx *c, Dec a, int64_t n, int l) { if (n < 0 || n > 38) iii_trap(c, "a decimal has 0 to 38 places", l); U128 m = mag(dec_m(a)); if (n < a.scale) m = half_even(m, a.scale - n); else if (!up10(&m, n - a.scale)) dec_far(c, l); return dec_new(a.hi < 0 ? -(I128)m : (I128)m, n); }
Dec dec_int(Ctx *c, int64_t v, int l) { (void)c; (void)l; return dec_new(v, 0); }
Dec dec_uint(Ctx *c, uint64_t v, int l) { (void)c; (void)l; return dec_new((I128)v, 0); }
static bool dec_read(Str s, Dec *out) { // `-12.50`, `1e3`
  const char *p = s.p, *e = p + s.n; bool minus = p < e && *p == '-', any = false, point = false; if (p < e && (*p == '-' || *p == '+')) p++; U128 m = 0; int64_t scale = 0, x = 0;
  for (; p < e; p++) { if (*p == '.' && !point) { point = true; continue; } if (*p < '0' || *p > '9') break; any = true; if (m > (DEC_MAX - (unsigned)(*p - '0')) / 10) return false; m = m * 10 + (unsigned)(*p - '0'); scale += point; }
  if (any && p < e && (*p | 32) == 'e') { p++; bool under = p < e && *p == '-'; if (p < e && (*p == '-' || *p == '+')) p++; if (p == e) return false; for (; p < e && *p >= '0' && *p <= '9' && x < 1000; p++) x = x * 10 + *p - '0'; if (under) x = -x; }
  if (!any || p != e) return false; scale -= x; if (scale < 0) { if (!up10(&m, -scale)) return false; scale = 0; } if (scale > 38) return false;
  *out = dec_new(minus ? -(I128)m : (I128)m, scale); return true;
}
bool text_dec(Ctx *c, Str s, Dec *out, int l) { (void)c; (void)l; *out = (Dec){0}; return dec_read(s, out); }
Dec dec_lit(Str s) { Dec d = {0}; dec_read(s, &d); return d; }
static int dec_show(char *o, Dec d) { char t[48], *p = t + 48, *q = o; U128 m = mag(dec_m(d)); int64_t k = 0; uint64_t part = 0; int left = 0; do { if (k && k == d.scale) *--p = '.'; if (!left) { left = 18; part = (uint64_t)(m % 1000000000000000000ull); m /= 1000000000000000000ull; } *--p = (char)('0' + part % 10); part /= 10; left--; k++; } while (m || part || k <= d.scale); if (d.hi < 0) *q++ = '-'; memcpy(q, p, (size_t)(t + 48 - p)); return (int)(q - o + (t + 48 - p)); }
Str dec_text(Ctx *c, Dec d, int l) { (void)l; char o[56]; return str_of_buf(c, o, (size_t)dec_show(o, d)); }
void put_dec(Buf *b, Dec d) { char o[56]; int n = dec_show(o, d); put_c(b, '"'); put_raw(b, o, (size_t)n); put_c(b, '"'); }
void put_dec_raw(Buf *b, Dec d) { char o[56]; put_raw(b, o, (size_t)dec_show(o, d)); }
bool get_dec(In *in, Dec *d) { ws(in); if (in->p < in->e && *in->p == '"') { Str t; return get_str(in, &t) && (dec_read(t, d) || bad(in, "a decimal is a text such as \"12.50\", of 38 figures at most")); } Str r; return get_skip(in, &r) && (dec_read(r, d) || bad(in, "a decimal is needed")); }
double dec_float(Ctx *c, Dec d, int l) { (void)c; (void)l; char o[57]; o[dec_show(o, d)] = 0; return strtod(o, NULL); }
bool float_dec(Ctx *c, double v, Dec *out, int l) { Buf b = {0}; *out = (Dec){0}; if (v - v != 0) return false; put_float(&b, v); bool ok = dec_read((Str){b.p, (int64_t)b.n}, out); free(b.p); (void)c; (void)l; return ok; }
int64_t dec_whole(Ctx *c, Dec d, int l) { U128 m = mag(dec_m(d)) / ten(d.scale > 38 ? 38 : d.scale); if (m > (U128)INT64_MAX + (d.hi < 0)) iii_trap(c, "number out of range", l); return (int64_t)(d.hi < 0 ? -(I128)m : (I128)m); }
int64_t dec_places(Ctx *c, Dec d, int l) { (void)c; (void)l; return d.scale; }

// ───────────────────────── reading JSON
static inline const char *to_quote(const char *p, const char *e) { // the next `"` or `\`
#if defined(__ARM_NEON)
  while (e - p >= 16) {
    uint8x16_t v = vld1q_u8((const uint8_t *)p);
    uint64_t k = nibbles(vorrq_u8(vceqq_u8(v, vdupq_n_u8('"')), vceqq_u8(v, vdupq_n_u8('\\'))));
    if (k) return p + (__builtin_ctzll(k) >> 2);
    p += 16;
  }
#elif defined(__SSE2__)
  while (e - p >= 16) {
    __m128i v = _mm_loadu_si128((const __m128i *)p);
    int k = _mm_movemask_epi8(_mm_or_si128(_mm_cmpeq_epi8(v, _mm_set1_epi8('"')), _mm_cmpeq_epi8(v, _mm_set1_epi8('\\'))));
    if (k) return p + __builtin_ctz((unsigned)k);
    p += 16;
  }
#endif
  while (p < e && *p != '"' && *p != '\\') p++;
  return p;
}
static int hex4(const char *p) { int v = 0; for (int i = 0; i < 4; i++) { char ch = p[i]; int d = ch >= '0' && ch <= '9' ? ch - '0' : (ch | 32) >= 'a' && (ch | 32) <= 'f' ? (ch | 32) - 'a' + 10 : -1; if (d < 0) return -1; v = v * 16 + d; } return v; }
static char *utf8(char *o, unsigned u) {
  if (u < 0x80) *o++ = (char)u;
  else if (u < 0x800) { *o++ = (char)(0xc0 | u >> 6); *o++ = (char)(0x80 | (u & 63)); }
  else if (u < 0x10000) { *o++ = (char)(0xe0 | u >> 12); *o++ = (char)(0x80 | (u >> 6 & 63)); *o++ = (char)(0x80 | (u & 63)); }
  else { *o++ = (char)(0xf0 | u >> 18); *o++ = (char)(0x80 | (u >> 12 & 63)); *o++ = (char)(0x80 | (u >> 6 & 63)); *o++ = (char)(0x80 | (u & 63)); }
  return o;
}
static NOINLINE bool str_escaped(In *in, const char *from, const char *p, Str *out) {
  const char *q = p; // find the end first
  while (q < in->e && *q != '"') q = to_quote(*q == '\\' ? q + 2 : q, in->e);
  if (q >= in->e) return bad(in, "a text does not end");
  char *o = region_alloc(in->rg, (size_t)(q - from)), *start = o;
  for (const char *r = from; r < q;) {
    if (*r != '\\') { *o++ = *r++; continue; }
    char ch = r[1]; r += 2;
    switch (ch) {
      case 'n': *o++ = '\n'; break; case 't': *o++ = '\t'; break; case 'r': *o++ = '\r'; break;
      case 'b': *o++ = '\b'; break; case 'f': *o++ = '\f'; break;
      case '"': case '\\': case '/': *o++ = ch; break;
      case 'u': {
        if (q - r < 4) return bad(in, "a bad \\u escape");
        int u = hex4(r); r += 4;
        if (u < 0) return bad(in, "a bad \\u escape");
        if (u >= 0xd800 && u < 0xdc00 && q - r >= 6 && r[0] == '\\' && r[1] == 'u') {
          int lo = hex4(r + 2);
          if (lo >= 0xdc00 && lo < 0xe000) { u = 0x10000 + ((u - 0xd800) << 10) + (lo - 0xdc00); r += 6; }
        }
        if (u >= 0xd800 && u < 0xe000) u = 0xfffd;
        o = utf8(o, (unsigned)u); break;
      }
      default: return bad(in, "a bad escape");
    }
  }
  *out = (Str){start, o - start}; in->p = q + 1;
  return true;
}
bool get_str(In *in, Str *out) {
  if (!take(in, '"')) return bad(in, "expected a text");
  const char *from = in->p, *p = to_quote(from, in->e);
  if (UNLIKELY(p >= in->e)) return bad(in, "a text does not end");
  if (UNLIKELY(*p == '\\')) return str_escaped(in, from, p, out);
  *out = (Str){from, p - from}; in->p = p + 1;
  return true;
}
bool get_int(In *in, int64_t *out) {
  ws(in);
  const char *p = in->p; bool neg = p < in->e && *p == '-'; p += neg;
  uint64_t v = 0; const char *d = p;
  while (p < in->e && *p >= '0' && *p <= '9') { if (__builtin_mul_overflow(v, 10, &v) || __builtin_add_overflow(v, (uint64_t)(*p - '0'), &v)) return bad(in, "an integer that is too big"); p++; }
  if (p == d) return bad(in, "expected an integer");
  if (p < in->e && (*p == '.' || *p == 'e' || *p == 'E')) {
    double f; if (!get_float(in, &f)) return false;
    if (f != floor(f) || fabs(f) > 9007199254740992.0) return bad(in, "expected an integer");
    *out = (int64_t)f; return true;
  }
  if (v > (uint64_t)INT64_MAX + neg) return bad(in, "an integer that is too big");
  *out = neg ? (int64_t)(0 - v) : (int64_t)v; in->p = p;
  return true;
}
bool get_float(In *in, double *out) {
  ws(in);
  char t[64]; size_t n = 0;
  while (in->p + n < in->e && n < 63) { char ch = in->p[n]; if (!((ch >= '0' && ch <= '9') || ch == '-' || ch == '+' || ch == '.' || ch == 'e' || ch == 'E')) break; t[n] = ch; n++; }
  if (!n) return bad(in, "expected a number");
  t[n] = 0; char *end; *out = strtod(t, &end);
  if (*end) return bad(in, "expected a number");
  in->p += n; return true;
}
bool get_bool(In *in, bool *out) {
  ws(in);
  if (in->e - in->p >= 4 && !memcmp(in->p, "true", 4)) { in->p += 4; *out = true; return true; }
  if (in->e - in->p >= 5 && !memcmp(in->p, "false", 5)) { in->p += 5; *out = false; return true; }
  return bad(in, "expected true or false");
}
bool get_null(In *in) { ws(in); if (in->e - in->p >= 4 && !memcmp(in->p, "null", 4)) { in->p += 4; return true; } return false; }
bool get_skip(In *in, Str *raw) {
  ws(in);
  const char *from = in->p, *p = from, *e = in->e; int depth = 0;
  while (p < e) {
    char ch = *p;
    if (ch == '"') {
      p++;
      for (;;) { p = to_quote(p, e); if (p >= e) return bad(in, "a text does not end"); if (*p == '"') break; p += 2; }
      p++; if (!depth) break;
    } else if (ch == '{' || ch == '[') { depth++; p++; }
    else if (ch == '}' || ch == ']') { if (!depth) break; p++; if (!--depth) break; }
    else if (!depth && (ch == ',' || ch == ' ' || ch == '\n')) break;
    else p++;
  }
  if (p == from || depth) return bad(in, "expected a value");
  if (raw) *raw = (Str){from, p - from};
  in->p = p; return true;
}

// JSON as RFC 8259 has it, all of it and nothing behind it. What comes from outside is looked at here once; later reads trust it.
#define WHOLE_DEEP 128
static const char *whole(const char *p, const char *e, int deep) {
  #define SPACE while (p < e && (*p == ' ' || *p == '\n' || *p == '\t' || *p == '\r')) p++
  SPACE; if (p >= e) return NULL;
  char ch = *p;
  if (ch == '"') {
    for (p++; p < e; p++) {
      if (*p == '"') return p + 1;
      if ((uint8_t)*p < 32) return NULL;
      if (*p != '\\') continue;
      if (++p >= e) return NULL;
      if (*p == 'u') { if (e - p < 5) return NULL; for (int i = 0; i < 4; i++) { char x = *++p; if (!((x >= '0' && x <= '9') || (x >= 'a' && x <= 'f') || (x >= 'A' && x <= 'F'))) return NULL; } }
      else if (!memchr("\"\\/bfnrt", *p, 8)) return NULL;
    }
    return NULL;
  }
  if (ch == '{' || ch == '[') {
    if (deep >= WHOLE_DEEP) return NULL;
    char end = ch == '{' ? '}' : ']';
    p++; SPACE; if (p < e && *p == end) return p + 1;
    for (;;) {
      if (ch == '{') { SPACE; if (p >= e || *p != '"' || !(p = whole(p, e, deep))) return NULL; SPACE; if (p >= e || *p++ != ':') return NULL; }
      if (!(p = whole(p, e, deep + 1))) return NULL;
      SPACE; if (p >= e) return NULL;
      if (*p == end) return p + 1;
      if (*p++ != ',') return NULL;
    }
  }
  if (ch == 't') return e - p >= 4 && !memcmp(p, "true", 4) ? p + 4 : NULL;
  if (ch == 'n') return e - p >= 4 && !memcmp(p, "null", 4) ? p + 4 : NULL;
  if (ch == 'f') return e - p >= 5 && !memcmp(p, "false", 5) ? p + 5 : NULL;
  #define DIGITS { if (p >= e || *p < '0' || *p > '9') return NULL; while (p < e && *p >= '0' && *p <= '9') p++; }
  if (*p == '-') p++;
  if (p < e && *p == '0') p++; else DIGITS
  if (p < e && *p == '.') { p++; DIGITS }
  if (p < e && (*p == 'e' || *p == 'E')) { p++; if (p < e && (*p == '+' || *p == '-')) p++; DIGITS }
  return p;
  #undef DIGITS
}
bool get_whole(In *in, Str *raw) {
  ws(in); const char *p = whole(in->p, in->e, 0), *e = in->e; if (!p) return false;
  *raw = (Str){in->p, p - in->p}; SPACE; return p == e;
  #undef SPACE
}
void unquote(Buf *b) { // the name that was put last, which has no quote in it
  size_t at = b->n - 1; while (b->p[at - 1] != '"') at--;
  memmove(b->p + at - 1, b->p + at, b->n - at - 1); b->n -= 2;
}

// The same value, in whatever order its fields are and however its numbers are written.
static bool json_eq(In *a, In *b, Region *rg) {
  ws(a); ws(b); if (a->p == a->e || b->p == b->e || a->depth > 200) return false; char h = *a->p; bool num = h == '-' || (h >= '0' && h <= '9');
  if (num) {
    char g = *b->p; if (g != '-' && (g < '0' || g > '9')) return false;
    Str x, y; if (!get_skip(a, &x) || !get_skip(b, &y)) return false; if (str_eq(x, y)) return true;
    In i = {x.p, x.p + x.n, rg, NULL, 0}, j = {y.p, y.p + y.n, rg, NULL, 0}; int64_t m, n; if (get_int(&i, &m) && i.p == i.e && get_int(&j, &n) && j.p == j.e) return m == n;
    i.p = x.p; j.p = y.p; double d, e; bool fx = memchr(x.p, '.', (size_t)x.n) || memchr(x.p, 'e', (size_t)x.n) || memchr(x.p, 'E', (size_t)x.n), fy = memchr(y.p, '.', (size_t)y.n) || memchr(y.p, 'e', (size_t)y.n) || memchr(y.p, 'E', (size_t)y.n);
    return fx == fy && get_float(&i, &d) && get_float(&j, &e) && d == e;
  }
  if (h != *b->p) return false;
  if (h == '"') { Str x, y; return get_str(a, &x) && get_str(b, &y) && str_eq(x, y); }
  if (h == '[') {
    a->p++; b->p++; a->depth++; if (take(a, ']')) return take(b, ']');
    do { if (take(b, ']') || !json_eq(a, b, rg)) return false; if (take(a, ']')) return take(b, ']'); } while (take(a, ',') && take(b, ','));
    return false;
  }
  if (h == '{') {
    Str all; In s = *b; if (!get_skip(b, &all)) return false; take(&s, '{'); int64_t n = 0, m = 0;
    a->p++; a->depth++;
    if (!take(a, '}')) do {
      Str k, g; if (!get_str(a, &k) || !take(a, ':')) return false; n++;
      In save = s; bool found = get_str(&s, &g) && take(&s, ':') && str_eq(g, k); // most often the order is the same
      if (!found) { s = (In){all.p, all.p + all.n, rg, NULL, 0}; take(&s, '{'); do { if (!get_str(&s, &g) || !take(&s, ':')) break; if ((found = str_eq(g, k))) break; if (!get_skip(&s, NULL)) break; } while (take(&s, ',')); }
      (void)save; if (!found || !json_eq(a, &s, rg)) return false; take(&s, ',');
    } while (take(a, ','));
    else return s.p < s.e && take(&s, '}');
    if (!take(a, '}')) return false;
    In c = {all.p, all.p + all.n, rg, NULL, 0}; take(&c, '{'); if (!take(&c, '}')) do { Str g; if (!get_str(&c, &g) || !take(&c, ':') || !get_skip(&c, NULL)) break; m++; } while (take(&c, ','));
    return n == m;
  }
  Str x, y; return get_skip(a, &x) && get_skip(b, &y) && str_eq(x, y);
}
bool json_same(Str a, Str b) { if (str_eq(a, b)) return true; Region rg = {0}; In i = {a.p, a.p + a.n, &rg, NULL, 0}, j = {b.p, b.p + b.n, &rg, NULL, 0}; bool same = json_eq(&i, &j, &rg); region_drop(&rg); return same; }
int64_t json_depth(Str s) { // how many lists and objects are around what is deepest in it
  int64_t d = 0, most = 0;
  for (const char *p = s.p, *e = s.p + s.n; p < e; p++) switch (*p) {
    case '"': for (p++; p < e && *p != '"'; p++) if (*p == '\\') p++; break;
    case '[': case '{': if (++d > most) most = d; break;
    case ']': case '}': d--;
  }
  return most;
}
void buf_insert(Buf *b, size_t at, const char *p, size_t n) { buf_need(b, n); memmove(b->p + at + n, b->p + at, b->n - at); memcpy(b->p + at, p, n); b->n += n; }

// ───────────────────────── time and chance
// In a test, time and chance come from the test: the same test sees the same ones each time.
static bool test_run; static int64_t test_ms; static uint64_t test_seed;
int64_t now_ms(void) { if (test_run) return test_ms++; struct timespec t; clock_gettime(CLOCK_REALTIME, &t); return (int64_t)t.tv_sec * 1000 + t.tv_nsec / 1000000; }
static int64_t tick_ms(void) { if (test_run) return test_ms; struct timespec t; clock_gettime(CLOCK_MONOTONIC_COARSE, &t); return (int64_t)t.tv_sec * 1000 + t.tv_nsec / 1000000; }
static int rnd_left;
static uint64_t rnd(void) { // from the system, in blocks
  static uint64_t pool[64];
  if (!rnd_left && test_run) { for (int i = 0; i < 64; i++) { uint64_t z = test_seed += 0x9e3779b97f4a7c15ull; z = (z ^ z >> 30) * 0xbf58476d1ce4e5b9ull; z = (z ^ z >> 27) * 0x94d049bb133111ebull; pool[i] = z ^ z >> 31; } rnd_left = 64; }
  if (!rnd_left) { if (getrandom(pool, sizeof pool, 0) != sizeof pool) abort(); rnd_left = 64; }
  return pool[--rnd_left];
}
static void uuid_write(char *o, uint64_t a, uint64_t b) {
  static const char H[] = "0123456789abcdef";
  a = (a & ~0xf000ull) | 0x4000; b = (b & ~(3ull << 62)) | (2ull << 62);
  int k = 0;
  for (int i = 0; i < 16; i++) { uint8_t x = (uint8_t)((i < 8 ? a : b) >> (56 - 8 * (i & 7))); if (i == 4 || i == 6 || i == 8 || i == 10) o[k++] = '-'; o[k++] = H[x >> 4]; o[k++] = H[x & 15]; }
}
Str time_text(Ctx *c, int64_t ms) { // RFC 3339, in UTC
  int64_t s = ms / 1000, m = ms % 1000; if (m < 0) { m += 1000; s--; }
  time_t t = (time_t)s; struct tm d; char o[64]; if (!gmtime_r(&t, &d) || d.tm_year > 8099 || d.tm_year < -1900) iii_fail(c, S("trap"), S("this time is not in the years 0 to 9999"));
  int n = snprintf(o, sizeof o, "%04d-%02d-%02dT%02d:%02d:%02d.%03dZ", d.tm_year + 1900, d.tm_mon + 1, d.tm_mday, d.tm_hour, d.tm_min, d.tm_sec, (int)m);
  return str_of_buf(c, o, (size_t)n);
}
bool text_time(Str s, int64_t *out) {
  int v[6] = {0}; const char *p = s.p, *e = s.p + s.n; static const int w[] = {4, 2, 2, 2, 2, 2}; static const char after[] = "--T::";
  for (int i = 0; i < 6; i++) {
    if (e - p < w[i]) return false;
    for (int k = 0; k < w[i]; k++, p++) { if (*p < '0' || *p > '9') return false; v[i] = v[i] * 10 + *p - '0'; }
    if (i == 2 && p == e) break; // a day alone starts at midnight
    if (i < 5) { if (p == e || (*p != after[i] && !(i == 2 && *p == ' '))) return false; p++; }
  }
  int64_t ms = 0, f = 100; if (p < e && *p == '.') { if (++p == e || *p < '0' || *p > '9') return false; for (; p < e && *p >= '0' && *p <= '9'; p++) { ms += (*p - '0') * f; f /= 10; } }
  int off = 0; if (p < e && (*p == 'Z' || *p == 'z')) p++; else if (e - p == 6 && (*p == '+' || *p == '-') && p[3] == ':' && strspn(p + 1, "0123456789") == 2 && p[4] >= '0' && p[4] < '6' && p[5] >= '0' && p[5] <= '9') { off = ((p[1] - '0') * 10 + p[2] - '0') * 60 + (p[4] - '0') * 10 + p[5] - '0'; if (*p == '-') off = -off; p += 6; }
  struct tm d = {.tm_year = v[0] - 1900, .tm_mon = v[1] - 1, .tm_mday = v[2], .tm_hour = v[3], .tm_min = v[4], .tm_sec = v[5]}, was = d;
  int64_t t = (int64_t)timegm(&d); if (p != e || d.tm_mon != was.tm_mon || d.tm_mday != was.tm_mday || d.tm_hour != was.tm_hour || d.tm_min != was.tm_min || v[5] > 59) return false;
  *out = (t - off * 60) * 1000 + ms; return true;
}
// ───────────────────────── time zones
// What a zone does: the changes that its file lists, and then the rule at its end. A machine without these files has the
// rule of today, for all years.
typedef struct { int kind, month, week, day; int64_t at; } ZoneDay; // `M3.2.0/2`, `J60/2` or `59/2`
typedef struct Zone { struct Zone *next; char name[64]; int64_t n, *when; int32_t *off, first, std, dst; bool rule, two; ZoneDay from, to; } Zone;
static Zone *zones;
static const struct { const char *rule, *names; } ZONES[] = {
#include "zones.h"
};
static bool zone_num(const char **p, int64_t *v) { if (**p < '0' || **p > '9') return false; for (*v = 0; **p >= '0' && **p <= '9' && *v < 100000; (*p)++) *v = *v * 10 + **p - '0'; return true; }
static bool zone_time(const char **p, int64_t *v) { // `-2:30`, in seconds
  int64_t s = 1, h = 0, m = 0, k = 0; if (**p == '-' || **p == '+') s = *(*p)++ == '-' ? -1 : 1;
  if (!zone_num(p, &h) || (**p == ':' && (++*p, !zone_num(p, &m))) || (**p == ':' && (++*p, !zone_num(p, &k)))) return false;
  *v = s * (h * 3600 + m * 60 + k); return h <= 167;
}
static bool zone_word(const char **p) { const char *q = *p; if (*q == '<') { while (*q && *q != '>') q++; if (!*q) return false; *p = q + 1; return true; } while ((*q | 32) >= 'a' && (*q | 32) <= 'z') q++; bool ok = q - *p >= 3; *p = q; return ok; }
static bool zone_day(const char **p, ZoneDay *d) {
  int64_t a, b = 0, e = 0; *d = (ZoneDay){.at = 7200}; if (*(*p)++ != ',') return false;
  if (**p == 'M') { ++*p; if (!zone_num(p, &a) || *(*p)++ != '.' || !zone_num(p, &b) || *(*p)++ != '.' || !zone_num(p, &e) || a < 1 || a > 12 || b < 1 || b > 5 || e > 6) return false; d->month = (int)a; d->week = (int)b; d->day = (int)e; }
  else { d->kind = **p == 'J' ? (++*p, 1) : 2; if (!zone_num(p, &a) || a > 365) return false; d->day = (int)a; }
  return **p != '/' || (++*p, zone_time(p, &d->at));
}
static bool zone_rule(Zone *z, const char *p) {
  int64_t v; if (!zone_word(&p) || !zone_time(&p, &v)) return false;
  z->std = (int32_t)-v; z->rule = true; if (!*p) return true;
  if (!zone_word(&p)) return false;
  z->dst = z->std + 3600; if (*p != ',') { if (!zone_time(&p, &v)) return false; z->dst = (int32_t)-v; }
  return z->two = zone_day(&p, &z->from) && zone_day(&p, &z->to) && !*p;
}
static int64_t days_of(int64_t y, int64_t m, int64_t d) { y -= m <= 2; int64_t era = (y >= 0 ? y : y - 399) / 400, yoe = y - era * 400, doy = (153 * (m + (m > 2 ? -3 : 9)) + 2) / 5 + d - 1; return era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468; }
static int64_t zone_change(const ZoneDay *d, int64_t y) { // on the clock of this zone
  int64_t jan = days_of(y, 1, 1), day; bool leap = days_of(y + 1, 1, 1) - jan == 366;
  if (d->kind == 1) day = jan + d->day - 1 + (leap && d->day > 59); else if (d->kind == 2) day = jan + d->day;
  else { int64_t a = days_of(y, d->month, 1), to = d->month == 12 ? a + 31 : days_of(y, d->month + 1, 1), w = ((a + 4) % 7 + 7) % 7; day = a + (d->day - w + 7) % 7 + 7 * (d->week - 1); while (day >= to) day -= 7; }
  return day * 86400 + d->at;
}
static int64_t be_int(const uint8_t *p, int n) { int64_t v = (int8_t)*p; while (--n) v = v * 256 + *++p; return v; }
static bool zone_file(Zone *z, const uint8_t *b, size_t n) { // RFC 9636: a part with short times, and then the one that counts
  int64_t c[6], skip = 0; if (n < 44 || memcmp(b, "TZif", 4) || b[4] < '2') return false;
  for (int part = 0;; part++) {
    if (n - (size_t)skip < 44) return false;
    const uint8_t *h = b + skip + 20; int w = part ? 8 : 4; for (int i = 0; i < 6; i++) { c[i] = be_int(h + i * 4, 4); if (c[i] < 0 || c[i] > 100000) return false; }
    int64_t len = c[3] * w + c[3] + c[4] * 6 + c[5] + c[2] * (w + 4) + c[1] + c[0]; if ((int64_t)n - skip - 44 < len) return false;
    if (!part) { skip += 44 + len; continue; }
    const uint8_t *t = b + skip + 44, *which = t + c[3] * 8, *kinds = which + c[3]; if (!c[4]) return false;
    z->when = malloc((size_t)(c[3] + 1) * 8); z->off = malloc((size_t)(c[3] + 1) * 4); if (!z->when || !z->off) abort();
    z->first = (int32_t)be_int(kinds, 4); z->n = c[3];
    for (int64_t i = 0; i < c[3]; i++) { if (which[i] >= c[4]) return false; z->when[i] = be_int(t + i * 8, 8); z->off[i] = (int32_t)be_int(kinds + which[i] * 6, 4); }
    const char *foot = (const char *)b + skip + 44 + len, *end = (const char *)b + n; char rule[128]; size_t k = 0;
    if (foot < end && *foot++ == '\n') while (foot < end && *foot != '\n' && k < 127) rule[k++] = *foot++;
    rule[k] = 0; return !k || zone_rule(z, rule);
  }
}
static Zone *zone_of(Str name) {
  if (name.n < 1 || name.n > 63) return NULL;
  for (Zone *z = zones; z; z = z->next) if (strlen(z->name) == (size_t)name.n && !memcmp(z->name, name.p, (size_t)name.n)) return z;
  for (int64_t i = 0; i < name.n; i++) { char ch = name.p[i]; if (!((ch | 32) >= 'a' && (ch | 32) <= 'z') && !(ch >= '0' && ch <= '9') && !(ch && strchr("_+-", ch)) && !(ch == '/' && i)) return NULL; }
  Zone *z = calloc(1, sizeof *z); if (!z) abort(); memcpy(z->name, name.p, (size_t)name.n);
  const char *own = getenv("TZDIR"); char path[512]; bool ok = false; uint8_t *b = malloc(1 << 20); if (!b) abort();
  for (int i = 0; i < 2 && !ok; i++) {
    if (i ? false : !own) continue;
    if (snprintf(path, sizeof path, "%s/%s", i ? "/usr/share/zoneinfo" : own, z->name) >= (int)sizeof path) continue;
    FILE *f = fopen(path, "rb"); if (!f) continue; size_t n = fread(b, 1, 1 << 20, f); fclose(f); ok = zone_file(z, b, n);
  }
  free(b);
  if (!ok) {
    free(z->when); free(z->off); *z = (Zone){0}; memcpy(z->name, name.p, (size_t)name.n); char word[70]; snprintf(word, sizeof word, " %s ", z->name);
    for (size_t i = 0; i < sizeof ZONES / sizeof *ZONES && !ok; i++) if (strstr(ZONES[i].names, word)) ok = zone_rule(z, ZONES[i].rule);
  }
  if (!ok) { free(z->when); free(z->off); free(z); return NULL; }
  z->next = zones; zones = z; return z;
}
/// How many seconds the clocks of a zone are ahead of UTC at this time.
bool zone_ahead(Ctx *c, int64_t ms, Str name, int64_t *out, int l) {
  (void)c; (void)l; Zone *z = zone_of(name); *out = 0; if (!z) return false;
  int64_t t = ms / 1000 - (ms % 1000 < 0);
  if (z->n && t < z->when[z->n - 1]) { int64_t a = 0, b = z->n; while (a < b) { int64_t m = (a + b) / 2; if (z->when[m] <= t) a = m + 1; else b = m; } *out = a ? z->off[a - 1] : z->first; return true; }
  if (!z->rule) { *out = z->n ? z->off[z->n - 1] : z->first; return true; }
  *out = z->std; if (!z->two || t > 1ll << 40 || t < -(1ll << 40)) return true;
  int64_t d = t / 86400 - (t % 86400 < 0), y = 1970 + d / 366 - (d < 0); while (days_of(y + 1, 1, 1) * 86400 - z->std <= t) y++; while (days_of(y, 1, 1) * 86400 - z->std > t) y--;
  int64_t on = zone_change(&z->from, y) - z->std, off = zone_change(&z->to, y) - z->dst;
  if (on < off ? t >= on && t < off : t >= on || t < off) *out = z->dst; return true;
}
// When they are ahead by another amount than at this time.
bool zone_next(Ctx *c, int64_t ms, Str name, int64_t *out, int l) {
  Zone *z = zone_of(name); int64_t is; *out = 0; if (!z || !zone_ahead(c, ms, name, &is, l)) return false;
  int64_t t = ms / 1000 - (ms % 1000 < 0), a = 0, b = z->n;
  while (a < b) { int64_t m = (a + b) / 2; if (z->when[m] <= t) a = m + 1; else b = m; }
  for (; a < z->n; a++) if (z->off[a] != is) { *out = z->when[a] * 1000; return true; }
  if (!z->rule || !z->two || t > 1ll << 40 || t < -(1ll << 40)) return false;
  if (z->n && t < z->when[z->n - 1]) t = z->when[z->n - 1];
  for (int64_t y = 1969 + t / 31556952, k = 0; k < 4; k++, y++) {
    int64_t at[2] = {zone_change(&z->from, y) - z->std, zone_change(&z->to, y) - z->dst}; int first = at[1] < at[0];
    for (int i = 0; i < 2; i++) { int w = i ^ first; if (at[w] > t && (w ? z->std : z->dst) != is) { *out = at[w] * 1000; return true; } }
  }
  return false;
}
int64_t int_bits(Ctx *c, int64_t x, int l) { (void)c; (void)l; return __builtin_popcountll((uint64_t)x); }
int64_t int_low(Ctx *c, int64_t x, int l) { (void)c; (void)l; return x ? __builtin_ctzll((uint64_t)x) : 64; }
bool text_int(Str s, int64_t *out) { In in = {s.p, s.p + s.n, NULL, NULL, 0}; return s.n && s.p[0] > ' ' && get_int(&in, out) && in.p == in.e; }
bool text_float(Str s, double *out) { In in = {s.p, s.p + s.n, NULL, NULL, 0}; return s.n && s.p[0] > ' ' && get_float(&in, out) && in.p == in.e; }
double random_float(void) { return (double)(rnd() >> 11) * 0x1p-53; }
Str uuid_text(Ctx *c) { char *o = alloc(c, 36); uuid_write(o, rnd(), rnd()); return (Str){o, 36}; }

// ───────────────────────── files
// What goes wrong is a number of the system, which the program asks for after it: no other fiber ran between.
static int file_no; static Str copy_to(Region *rg, Str s);
int64_t file_why(Ctx *c, int l) { (void)c; (void)l; return file_no == ENOENT || file_no == ENOTDIR ? 1 : file_no == EACCES || file_no == EPERM || file_no == EROFS ? 2 : file_no == EEXIST || file_no == ENOTEMPTY ? 3 : 4; }
Str file_says(Ctx *c, int l) { (void)l; return copy_to(c->rg, (Str){strerror(file_no), (int64_t)strlen(strerror(file_no))}); }
static char *c_text(Ctx *c, Str s) { // a path with a zero in it would be another one
  if (s.n && memchr(s.p, 0, (size_t)s.n)) { file_no = EINVAL; return NULL; }
  char *p = alloc(c, (size_t)s.n + 1); if (s.n) memcpy(p, s.p, (size_t)s.n); p[s.n] = 0; return p;
}
// The folders, hosts and ports that the resources of this worker name. Nothing else of this machine is there for it.
enum { IN_FOLDER, IN_HOST, IN_PORT };
typedef struct { char *said, *at, *real; size_t n; int kind; bool reads; } Place;
static Place *places; static int64_t place_n; static const char *hold_to; static bool test_real, held; // `held`: the system holds this process to them
// Without `.`, `//` and a slash at the end. `..` goes up, since only who starts the worker can write one.
static char *path_clean(const char *base, const char *p) {
  char *o = malloc(strlen(base) + strlen(p) + 3); size_t n = 0; if (!o) abort();
  for (int k = *p == '/'; k < 2; k++) for (const char *q = k ? p : base; *q;) {
    while (*q == '/') q++;
    size_t m = strcspn(q, "/");
    if (m == 2 && q[0] == '.' && q[1] == '.') { while (n && o[--n] != '/') {} } else if (m && !(m == 1 && *q == '.')) { o[n++] = '/'; memcpy(o + n, q, m); n += m; }
    q += m;
  }
  if (!n) o[n++] = '/';
  o[n] = 0; return o;
}
static pid_t mother;
static char *my_folder(void) { char *d = getenv("III_COMPOSE_DIR"); char *w = d && *d == '/' && !test_run ? strdup(d) : getcwd(NULL, 0); if (!w) abort(); return w; }
Str my_place(Ctx *c, int l) { (void)l; char *w = my_folder(); Str s = copy_to(c->rg, (Str){w, (int64_t)strlen(w)}); free(w); return s; }
static int64_t place_from(Ctx *c);
Str place_at(Ctx *c, int64_t i, int64_t kind, bool reads, Str said, int l) {
  (void)l; i += place_from(c);
  if (i >= place_n) { places = realloc(places, (size_t)(i + 1) * sizeof *places); if (!places) abort(); memset(places + place_n, 0, (size_t)(i + 1 - place_n) * sizeof *places); place_n = i + 1; }
  Place *p = &places[i];
  if (held && p->said && (!test_run || test_real)) return copy_to(c->rg, (Str){p->at, (int64_t)p->n}); // settings that change later do not move it
  if (!p->said || (int64_t)strlen(p->said) != said.n || memcmp(p->said, said.p, (size_t)said.n)) {
    char *t = c_text(c, said); if (!t) t = "";
    free(p->said); free(p->at); free(p->real); *p = (Place){.said = strdup(t), .kind = (int)kind, .reads = reads};
    if (kind != IN_FOLDER) p->at = strdup(t);
    else if (*t) {
      char *b = my_folder();
      // A test has a folder of its own in place of each, and it is empty.
      if (test_run && !test_real) { char own[32]; snprintf(own, sizeof own, "places/%d", (int)i); p->at = path_clean(b, own); char *s = strrchr(p->at, '/'); *s = 0; (void)mkdir(p->at, 0777); *s = '/'; (void)mkdir(p->at, 0777); }
      else { p->at = path_clean(b, t); if (!reads) { for (char *q = p->at + 1; *q; q++) if (*q == '/') { *q = 0; (void)mkdir(p->at, 0777); *q = '/'; } (void)mkdir(p->at, 0777); } } // it is there from the start
      free(b);
    } else p->at = strdup("");
    p->n = strlen(p->at);
  }
  return copy_to(c->rg, (Str){p->at, (int64_t)p->n});
}
static bool lies_in(const char *p, const char *root, size_t n) { return n == 1 || (!strncmp(p, root, n) && (p[n] == 0 || p[n] == '/')); }
// Whether a path is in a folder of a resource, also after its links. `itself`: what is at its end may be a link that leads away.
static bool allowed(char *p, bool writes, bool itself) {
  file_no = EACCES;
  for (const char *q = p; (q = strstr(q, "..")); q += 2) if ((q == p || q[-1] == '/') && (!q[2] || q[2] == '/')) return false;
  for (int64_t i = 0; i < place_n; i++) {
    Place *r = &places[i]; if (!r->said || r->kind != IN_FOLDER || !r->n || (writes && r->reads) || !lies_in(p, r->at, r->n)) continue;
    if (r->n == 1) return true;
    if (!r->real && !(r->real = realpath(r->at, NULL))) return true; // the folder is not there, so nothing in it is a link
    char *t = strdup(p); if (!t) abort(); bool ok = true;
    if (itself && strlen(t) > r->n) { char *s = strrchr(t, '/'); if (s) *s = 0; }
    while (strlen(t) > r->n) { // the longest part of it that is there
      char *real = realpath(t, NULL); if (real) { ok = lies_in(real, r->real, strlen(r->real)); free(real); break; }
      struct stat st; if (lstat(t, &st) == 0 || (errno != ENOENT && errno != ENOTDIR)) { ok = false; break; } // a link to nothing would make a file there
      char *s = strrchr(t, '/'); if (!s) break; *s = 0;
    }
    free(t); if (ok) return true;
  }
  return false;
}
static volatile bool looked_in; // see `tick`
static char *file_path(Ctx *c, Str s, bool writes, bool itself) { looked_in = true; char *p = c_text(c, s); return p && allowed(p, writes, itself) ? p : NULL; }
static bool file_ok(bool ok) { if (!ok) file_no = errno; return ok; }
// From a place on, `most` bytes at most; below zero is all of it.
bool file_read(Ctx *c, Str path, int64_t from, int64_t most, Str *out, int l) {
  (void)l; *out = S(""); char *p = file_path(c, path, false, false); if (!p) return false;
  int f = open(p, O_RDONLY | O_CLOEXEC); if (!file_ok(f >= 0)) return false;
  struct stat st; if (!file_ok(fstat(f, &st) == 0)) { close(f); return false; }
  if (S_ISDIR(st.st_mode)) { close(f); file_no = EISDIR; return false; }
  if (from > 0 && !file_ok(lseek(f, from, SEEK_SET) >= 0)) { close(f); return false; }
  // The size is what the system says, and `/proc` says 0.
  int64_t left = st.st_size > from ? st.st_size - from : 0; if (most >= 0 && left > most) left = most;
  size_t cap = (size_t)left + 1, n = 0; if (most >= 0 && !left) cap = (size_t)(most < 65536 ? most : 65536) + 1;
  char *q = malloc(cap);
  for (;;) {
    if (most >= 0 && (int64_t)n >= most) break;
    if (n == cap) q = realloc(q, cap *= 2);
    size_t want = cap - n; if (most >= 0 && (int64_t)want > most - (int64_t)n) want = (size_t)(most - (int64_t)n);
    moment++; ssize_t k = read(f, q + n, want);
    if (k < 0 && errno == EINTR) continue;
    if (k < 0) { file_no = errno; free(q); close(f); return false; }
    if (!k) break;
    n += (size_t)k;
  }
  close(f); char *r = alloc(c, n); memcpy(r, q, n); free(q); *out = (Str){r, (int64_t)n}; return true;
}
static bool write_all(int f, Str b) { while (b.n) { ssize_t k = write(f, b.p, (size_t)b.n); if (k < 0) { if (errno == EINTR) continue; return false; } b.p += k; b.n -= k; } return true; }
// The disk takes its time, so a thread of its own writes, and the other calls go on. In a test nothing waits.
typedef struct { const char *p; Str b; char *aside; int64_t how, mode; int no, tell[2]; } Put;
static int file_put_(Put *k) {
  mode_t m = k->mode >= 0 ? (mode_t)k->mode : 0666;
  if (k->how) {
    int f = open(k->p, O_WRONLY | O_CREAT | O_CLOEXEC | (k->how == 1 ? O_APPEND : O_EXCL), m); if (f < 0) return errno;
    int no = write_all(f, k->b) ? 0 : errno; return close(f) == 0 || no ? no : errno;
  }
  struct stat st; bool old = stat(k->p, &st) == 0; if (old && k->mode < 0) m = st.st_mode & 07777;
  // What is no usual file, such as a pipe, is only written.
  if (old && !S_ISREG(st.st_mode)) { int f = open(k->p, O_WRONLY | O_CLOEXEC); if (f < 0) return errno; int no = write_all(f, k->b) ? 0 : errno; close(f); return no; }
  char *real = old ? realpath(k->p, NULL) : NULL; // the file that a link names, and not the link
  const char *to = real ? real : k->p; size_t n = strlen(to); char *aside = malloc(n + 48); static int64_t each;
  snprintf(aside, n + 48, "%s.%d.%d", to, (int)getpid(), (int)(__atomic_add_fetch(&each, 1, __ATOMIC_RELAXED) % 1000000));
  int f = open(aside, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, m), no = f < 0 ? errno : 0;
  if (f >= 0) {
    if (!(((!old && k->mode < 0) || fchmod(f, m) == 0) && write_all(f, k->b) && (test_run || fdatasync(f) == 0))) no = errno;
    if (close(f) && !no) no = errno;
    if (!no && rename(aside, to)) no = errno;
    if (no) unlink(aside);
    // That the file has its name is on the disk when its folder is.
    else if (!test_run) { char *e = strrchr(aside, '/'); if (e) e[e == aside] = 0; int d = open(e ? aside : ".", O_RDONLY | O_CLOEXEC); if (d >= 0) { (void)fsync(d); close(d); } }
  }
  free(real); free(aside); return no;
}
static void *file_put_on(void *p) { Put *k = p; k->no = file_put_(k); char one = 1; while (write(k->tell[1], &one, 1) < 0 && errno == EINTR) {} return NULL; }
static bool net_wait(Ctx *c, int fd, short ev, int64_t until);
static void test_others(Ctx *c);
// Beside it first, and then in its place, so that nobody ever reads half of it. `how`: 1 is at its end, 2 only when it is new.
bool file_write(Ctx *c, Str path, Str b, int64_t how, int64_t mode, int l) {
  (void)l; Put k = {.b = b, .how = how, .mode = mode, .p = file_path(c, path, true, false)}; if (!k.p) return false;
  if (test_run && !how && c->fiber) test_others(c);
  // At the end of a file, the lines of two calls keep their order.
  if (how || test_run || !c->fiber || pipe(k.tell)) k.no = file_put_(&k);
  else {
    sigset_t all, was; sigfillset(&all); pthread_sigmask(SIG_SETMASK, &all, &was); pthread_t t; int no = pthread_create(&t, NULL, file_put_on, &k); pthread_sigmask(SIG_SETMASK, &was, NULL);
    if (no) k.no = file_put_(&k); else { (void)net_wait(c, k.tell[0], POLLIN, INT64_MAX); pthread_join(t, NULL); }
    close(k.tell[0]); close(k.tell[1]);
  }
  file_no = k.no; return !k.no;
}
// The names in a folder, with a slash after each.
bool file_list(Ctx *c, Str path, Str *out, int l) {
  (void)l; *out = S(""); char *p = file_path(c, path, false, false); if (!p) return false;
  DIR *d = opendir(p); if (!file_ok(d != NULL)) return false;
  Buf b = {0}; moment++; for (struct dirent *e; (e = readdir(d));) if (strcmp(e->d_name, ".") && strcmp(e->d_name, "..")) put_raw(&b, e->d_name, strlen(e->d_name)), put_c(&b, '/');
  closedir(d); char *r = alloc(c, b.n); memcpy(r, b.p ? b.p : "", b.n); *out = (Str){r, (int64_t)b.n}; free(b.p); return true;
}
// 0: how many bytes, 1: when it changed, in milliseconds, 2: what it is, 3: who may do what.
bool file_info(Ctx *c, Str path, int64_t what, int64_t *out, int l) {
  (void)l; *out = 0; char *p = file_path(c, path, false, what == 2); struct stat st; if (!p || !file_ok(lstat(p, &st) == 0)) return false;
  bool link = S_ISLNK(st.st_mode); if (link && what != 2 && stat(p, &st)) { file_no = errno; return false; }
#if defined(__APPLE__)
  struct timespec at = st.st_mtimespec;
#else
  struct timespec at = st.st_mtim;
#endif
  *out = what == 0 ? st.st_size : what == 1 ? (int64_t)at.tv_sec * 1000 + at.tv_nsec / 1000000 : what == 3 ? st.st_mode & 07777 : link ? 2 : S_ISDIR(st.st_mode) ? 1 : S_ISREG(st.st_mode) ? 0 : 3;
  return true;
}
bool file_sync(Ctx *c, Str path, int l) { (void)l; char *a = file_path(c, path, false, true); if (!a) return false; int fd = open(a, O_RDONLY | O_CLOEXEC); if (!file_ok(fd >= 0)) return false; bool ok = file_ok(fsync(fd) == 0); close(fd); return ok; }
bool file_names(Ctx *c, Str path, int64_t *out, int l) { (void)l; *out = 0; char *a = file_path(c, path, false, false); struct stat s; if (!a || !file_ok(lstat(a, &s) == 0)) return false; *out = (int64_t)s.st_nlink; return true; }
bool file_lock(Ctx *c, Str path, int64_t *out, int l) { // -1: another program has it
  (void)l; *out = -1; char *a = file_path(c, path, false, true); if (!a) return false; int fd = open(a, O_RDWR | O_CREAT | O_CLOEXEC, 0600); if (!file_ok(fd >= 0)) return false;
  if (flock(fd, LOCK_EX | LOCK_NB) == 0) { *out = fd; return true; }
  bool busy = errno == EWOULDBLOCK || errno == EINTR; if (!busy) file_ok(false); close(fd); return busy;
}
bool file_unlock(Ctx *c, int64_t id, int l) { (void)c; (void)l; return id > 2 && flock((int)id, LOCK_UN) == 0 && close((int)id) == 0; }
bool file_move(Ctx *c, Str from, Str to, int l) { (void)l; char *a = file_path(c, from, true, true), *b = file_path(c, to, true, true); return a && b && file_ok(rename(a, b) == 0); }
bool file_link(Ctx *c, Str at, Str to, int l) { (void)l; char *a = file_path(c, at, true, true), *b = file_path(c, to, false, false); return a && b && file_ok(symlink(b, a) == 0); }
bool file_mode(Ctx *c, Str path, int64_t mode, int l) { (void)l; char *p = file_path(c, path, true, false); return p && file_ok(chmod(p, (mode_t)mode) == 0); }
bool file_folder(Ctx *c, Str path, int l) { // and those that it is in
  (void)l; char *p = file_path(c, path, true, false); if (!p) return false;
  for (char *q = p + 1; *q; q++) if (*q == '/') { *q = 0; (void)mkdir(p, 0777); *q = '/'; }
  if (mkdir(p, 0777) == 0) return true;
  struct stat st; int no = errno; if (no == EEXIST && stat(p, &st) == 0 && S_ISDIR(st.st_mode)) return true;
  file_no = no; return false;
}
// A folder goes with all that is in it. A link goes, and what it names stays.
static bool file_gone(const char *p, int deep) {
  struct stat st; if (!file_ok(lstat(p, &st) == 0)) return false;
  if (!S_ISDIR(st.st_mode)) return file_ok(unlink(p) == 0);
  if (deep > 500) { file_no = ELOOP; return false; }
  DIR *d = opendir(p); if (!file_ok(d != NULL)) return false;
  bool ok = true;
  for (struct dirent *e; ok && (e = readdir(d));) if (strcmp(e->d_name, ".") && strcmp(e->d_name, "..")) { char *q = NULL; if (asprintf(&q, "%s/%s", p, e->d_name) < 0) abort(); ok = file_gone(q, deep + 1); free(q); }
  closedir(d); return ok && file_ok(rmdir(p) == 0);
}
bool file_remove(Ctx *c, Str path, int l) { (void)l; char *p = file_path(c, path, true, true); return p && file_gone(p, 0); }
bool file_real(Ctx *c, Str path, Str *out, int l) { (void)l; *out = S(""); char *p = file_path(c, path, false, false); if (!p) return false; char *r = realpath(p, NULL); if (!file_ok(r != NULL)) return false; *out = copy_to(c->rg, (Str){r, (int64_t)strlen(r)}); free(r); return true; }
bool env_place(Ctx *c, Str name, Str *out, int l) { (void)l; *out = S(""); char *n = c_text(c, name); const char *v = n ? getenv(n) : NULL; if (!v) return false; *out = (Str){v, (int64_t)strlen(v)}; return true; }
// A test has an empty environment: what is in the real one belongs to who runs it.
bool env_get(Ctx *c, Str name, Str *out, int l) { if (test_run && !test_real) { *out = S(""); return false; } return env_place(c, name, out, l); }

// ───────────────────────── fibers
static void tasks_wait(Ctx *c); static void tasks_of(Ctx *c, Task *until);
typedef struct Conn Conn;
struct Fiber { Invocation *of; Conn *conn; void *sp; char *stack; Fiber *next; void (*body)(Fiber *); void *arg; int64_t i; bool timed, naps, woken; int32_t slot, cleans; uint32_t gen; int64_t ns; Ctx ctx; }; // `naps`: it sleeps until something comes, and no longer
enum { STACK = 1024 * 1024, GUARD = 64 * 1024, SOFT = 64 * 1024, MAIN = 64 * 1024 * 1024 }; // most of it is never touched, and so never there
static Fiber *idle, *ready, **ready_end = &ready, *running;
static void *main_sp;
void iii_switch(void **save, void *to) __asm__("iii_switch");
#if defined(__x86_64__)
__asm__(".text\n.globl iii_switch\niii_switch:\n push %rbp\n push %rbx\n push %r12\n push %r13\n push %r14\n push %r15\n"
        " mov %rsp,(%rdi)\n mov %rsi,%rsp\n pop %r15\n pop %r14\n pop %r13\n pop %r12\n pop %rbx\n pop %rbp\n ret\n");
#elif defined(__aarch64__)
__asm__(".text\n.globl iii_switch\niii_switch:\n sub sp, sp, #176\n stp x19, x20, [sp]\n stp x21, x22, [sp, #16]\n stp x23, x24, [sp, #32]\n stp x25, x26, [sp, #48]\n"
        " stp x27, x28, [sp, #64]\n stp x29, x30, [sp, #80]\n stp d8, d9, [sp, #96]\n stp d10, d11, [sp, #112]\n stp d12, d13, [sp, #128]\n stp d14, d15, [sp, #144]\n"
        " mov x9, sp\n str x9, [x0]\n mov sp, x1\n"
        " ldp x19, x20, [sp]\n ldp x21, x22, [sp, #16]\n ldp x23, x24, [sp, #32]\n ldp x25, x26, [sp, #48]\n ldp x27, x28, [sp, #64]\n ldp x29, x30, [sp, #80]\n"
        " ldp d8, d9, [sp, #96]\n ldp d10, d11, [sp, #112]\n ldp d12, d13, [sp, #128]\n ldp d14, d15, [sp, #144]\n add sp, sp, #176\n ret\n");
#else
#error "there are fibers for x86-64 and arm64"
#endif
static void *stack_top(char *stack, size_t size, void (*start)(void)) {
  void **sp = (void **)(stack + size - 16);
#if defined(__aarch64__)
  sp -= 22; memset(sp, 0, 176); sp[11] = (void *)start;
#else
  *--sp = NULL; *--sp = (void *)start; sp -= 6; memset(sp, 0, 48);
#endif
  return sp;
}
static void use(Conn *k); static Conn *here(void);
static void wake(Fiber *f) { if (f->woken) return; f->woken = true; f->next = NULL; *ready_end = f; ready_end = &f->next; }
// What runs now, for a failure that comes from outside of its code: it takes too long, or its stack is over.
static Ctx *volatile cur; static uint64_t volatile turn;
// `looked_in`: what runs now has looked at the memory that the calls of this worker share, and nobody else may change it
// before it waits. `half`: a change of it is on the disk, and not yet in the memory.
static volatile bool half, ticks; static void again(long us);
enum { TICK = 5000 };
static inline void ticking(void) { if (UNLIKELY(!ticks)) { ticks = true; again(TICK); } }
static int64_t slice_at; static int64_t mono(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return (int64_t)t.tv_sec * 1000000000 + t.tv_nsec; }
static void park(void) { Fiber *f = running; if (f->timed) f->ns += mono() - slice_at; iii_switch(&f->sp, main_sp); cur = &f->ctx; }
static void fiber_main(void) { for (;;) { Fiber *f = running; f->body(f); f->next = idle; idle = f; park(); } }
static Fiber *fiber(void (*body)(Fiber *), void *arg) {
  Fiber *f = idle;
  if (f) idle = f->next;
  else {
    f = calloc(1, sizeof *f);
    f->stack = mmap(NULL, STACK, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    if (f->stack == MAP_FAILED) abort();
    mprotect(f->stack, GUARD + SOFT, PROT_NONE); // the call that runs off the end fails: see `fault`
    f->sp = stack_top(f->stack, STACK, fiber_main);
  }
  f->body = body; f->arg = arg; f->conn = here(); f->timed = false; f->of = NULL;
  return f;
}
static Fiber *fiber_of(Invocation *v, void (*body)(Fiber *), void *arg) { Fiber *f = fiber(body, arg); f->of = v; return f; }
static bool kept_back(Fiber *f);
static void go(Fiber *f) { use(f->conn); running = f; f->woken = false; turn++; ticking(); looked_in = half = false; if (f->timed) slice_at = mono(); iii_switch(&main_sp, f->sp); running = NULL; cur = NULL; }
static void run_ready(void) {
  while (ready) {
    Fiber *f = ready; ready = f->next; if (!ready) ready_end = &ready;
    if (f->of && kept_back(f)) continue;
    go(f);
  }
}

// ───────────────────────── failures
static size_t frame_at; static bool frame_open; // a message that is being written, which a failure takes back
_Noreturn void iii_fail(Ctx *c, Str code, Str msg) { if (frame_open) { tx.n = frame_at; frame_open = false; } c->fail_code = code; c->fail_msg = msg; c->of_call = false; LEAP(c->catch, 1); }
_Noreturn COLD void iii_trap(Ctx *c, const char *what, int line) {
  char t[200]; int n = line > 0 ? snprintf(t, sizeof t, "%s at line %d", what, line) : snprintf(t, sizeof t, "%s", what);
  iii_fail(c, S("trap"), str_of_buf(c, t, (size_t)n));
}

// A call that never ends, or that calls itself without end, fails alone: the worker goes on. A signal finds it. It can
// only be cut off in its own code, where nothing of the runtime is half done, so a signal in the runtime comes again.
static void more_memory(size_t n) {
  if (used_bytes + n > most_bytes && cur) iii_fail(cur, S("out_of_memory"), S("it needs more memory than III_MEMORY gives it"));
  used_bytes += n;
}
static char *main_stack; static volatile bool deep; static int step_limit = 10; static int waited, quiet; static uint64_t seen_turn;
int str_cmp(Str a, Str b); static int serve(void);
static bool in_program(void *u) {
#if defined(__APPLE__) && defined(__aarch64__)
  uintptr_t pc = (uintptr_t)__darwin_arm_thread_state64_get_pc(((ucontext_t *)u)->uc_mcontext->__ss);
#elif defined(__APPLE__)
  uintptr_t pc = (uintptr_t)((ucontext_t *)u)->uc_mcontext->__ss.__rip;
#elif defined(__aarch64__)
  uintptr_t pc = ((ucontext_t *)u)->uc_mcontext.pc;
#else
  uintptr_t pc = (uintptr_t)((ucontext_t *)u)->uc_mcontext.gregs[REG_RIP];
#endif
#if defined(__APPLE__)
  extern const char __start_iii_rt[] __asm("section$start$__TEXT$iii_rt");
#else
  extern const char __start_iii_rt[];
#endif
  uintptr_t to = (uintptr_t)code_to;
  if (!to) to = (uintptr_t)__start_iii_rt; // a development build: the program is all that is before the runtime
  return pc >= (uintptr_t)code_from && pc < to;
}
static char *stack_now(size_t *size) { if (running) { *size = STACK; return running->stack; } *size = MAIN; return main_stack; }
static void again(long us) { struct itimerval t = {.it_interval = {0, TICK}, .it_value = {us / 1000000, us % 1000000}}; setitimer(ITIMER_REAL, &t, NULL); }
// A call that computes for long lets the others go first: the signal stops it wherever it is, and it goes on from there
// later, on a stack of its own. Nobody can tell, as long as it has not looked at the memory that they share. Until then
// nothing else of the same call runs, and what comes for it is kept elsewhere (`Invocation.late`).
static bool in_turn(void);
static void tick(int s, siginfo_t *i, void *u) {
  (void)s; (void)i; Ctx *c = cur;
  if (!c) { waited = 0; if (++quiet > 20) { struct itimerval none = {0}; ticks = false; setitimer(ITIMER_REAL, &none, NULL); } return; }
  quiet = 0;
  if (deep) {
    if (!in_program(u)) { again(20); return; }
    size_t n; char *p = stack_now(&n); deep = false; mprotect(p, GUARD + SOFT, PROT_NONE); again(TICK);
    iii_fail(c, S("recursion"), S("it calls itself more often than its stack has place for"));
  }
  if (turn != seen_turn) { seen_turn = turn; waited = 0; }
  ++waited;
  bool end = step_limit && waited >= step_limit * (1000000 / TICK);
  if (!end && !in_turn()) return;
  if (!in_program(u) || half) { again(1000); return; }
  if (!end) { raise(SIGURG); return; } // it comes as this one ends, on the stack of the call
  waited = 0; static char t[96]; int n = snprintf(t, sizeof t, "it ran for %d s without an end and without waiting for anything", step_limit); iii_fail(c, S("too_long"), (Str){t, n});
}
static void rest(int s, siginfo_t *i, void *u);
static void fault(int s, siginfo_t *i, void *u) {
  size_t n; char *p = stack_now(&n), *at = i->si_addr;
  if (p && at >= p + GUARD && at < p + GUARD + SOFT && cur) {
    if (in_program(u) && !half) iii_fail(cur, S("recursion"), S("it calls itself more often than its stack has place for"));
    mprotect(p + GUARD, SOFT, PROT_READ | PROT_WRITE); deep = true; again(20); return; // the runtime ends what it does first
  }
  signal(s, SIG_DFL);
}
static void watch(void) {
  static char other[64 * 1024]; stack_t st = {.ss_sp = other, .ss_size = sizeof other}; sigaltstack(&st, NULL);
  signal(SIGPIPE, SIG_IGN);
  struct sigaction a = {.sa_sigaction = fault, .sa_flags = SA_SIGINFO | SA_ONSTACK | SA_NODEFER}; sigaction(SIGSEGV, &a, NULL); sigaction(SIGBUS, &a, NULL);
  const char *m = getenv("III_MEMORY"); if (m && atoll(m) > 0) most_bytes = (size_t)atoll(m) << 20;
  const char *t = getenv("III_STEP"); if (t && atoi(t) > 0) step_limit = atoi(t);
  a.sa_sigaction = tick; a.sa_flags |= SA_RESTART; sigaddset(&a.sa_mask, SIGURG); sigaction(SIGALRM, &a, NULL);
  struct sigaction b = {.sa_sigaction = rest, .sa_flags = SA_SIGINFO | SA_NODEFER | SA_RESTART}; sigaction(SIGURG, &b, NULL);
}

// ───────────────────────── the connection
// Each worker of the program has its own, and the engine sees them as it would see two programs. `tx` is that of the
// worker that runs now.
typedef struct Chan Chan;
static void chan_heard(Chan *k, const char *p, size_t n, bool raw), chan_over(Chan *k, int code, const char *why, size_t n), chan_told(Str type, Str id, Str data, Str error);
struct Conn { const Part *part; Chan *chan; Buf spans, logs; int fd; void *tls; Buf rx; size_t rx_at; Buf whole; bool in_parts, raw_parts; Buf tx; size_t tx_sent; bool up; int wait; int64_t next, since; int begun; size_t asks; };
static Conn *conns, *on;
static void use(Conn *k) { if (k == on) return; on->tx = tx; on = k; tx = k->tx; }
#define sock (on->fd)
#define rx (on->rx)
#define rx_at (on->rx_at)
#define whole (on->whole)
#define in_parts (on->in_parts)
#define tx_sent (on->tx_sent)
static Conn *here(void) { return on; }

// ── wss://
// The TLS is the OpenSSL of the machine, loaded when the first address asks for it. So the machine's updates reach a
// worker without a new build, and a worker that does not need it carries none of it.
static struct {
  void *ctx;
  void *(*new_)(void *); void (*free_)(void *); int (*set_fd)(void *, int), (*connect)(void *), (*read)(void *, void *, int), (*write)(void *, const void *, int), (*get_error)(const void *, int), (*set1_host)(void *, const char *);
  long (*ctrl)(void *, int, long, void *), (*verify_result)(const void *); void *(*param)(void *); int (*param_ip)(void *, const char *);
  void (*err_clear)(void), (*set_verify)(void *, int, void *); int (*shutdown)(void *), (*set_alpn)(void *, const unsigned char *, unsigned); unsigned long (*err_last)(void); void (*err_text)(unsigned long, char *, size_t); const char *(*verify_text)(long); void *lib;
} ssl;
static const char *tls_load(void) {
  if (ssl.ctx) return NULL;
  static const char *const names[] = {
#if defined(__APPLE__)
    "/opt/homebrew/opt/openssl@3/lib/libssl.3.dylib", "/usr/local/opt/openssl@3/lib/libssl.3.dylib", "libssl.3.dylib",
#else
    "libssl.so.3", "libssl.so.1.1",
#endif
  };
  const char *own = getenv("III_LIBSSL"); void *l = own && *own ? dlopen(own, RTLD_NOW | RTLD_GLOBAL) : NULL;
  for (size_t i = 0; !l && i < sizeof names / sizeof *names; i++) l = dlopen(names[i], RTLD_NOW | RTLD_GLOBAL);
  if (!l) return "wss:// needs OpenSSL 1.1 or 3, and this machine has none\n  fix: install it (the package is libssl3, openssl-libs or openssl@3), or say where it is in III_LIBSSL";
  void *(*method)(void), *(*ctx_new)(void *); long (*ctx_ctrl)(void *, int, long, void *); int (*ctx_paths)(void *); void (*ctx_verify)(void *, int, void *);
  struct { void *to; const char *name; } need[] = {{&method, "TLS_client_method"}, {&ctx_new, "SSL_CTX_new"}, {&ctx_ctrl, "SSL_CTX_ctrl"}, {&ctx_paths, "SSL_CTX_set_default_verify_paths"}, {&ctx_verify, "SSL_CTX_set_verify"},
    {&ssl.new_, "SSL_new"}, {&ssl.free_, "SSL_free"}, {&ssl.set_fd, "SSL_set_fd"}, {&ssl.connect, "SSL_connect"}, {&ssl.read, "SSL_read"}, {&ssl.write, "SSL_write"}, {&ssl.get_error, "SSL_get_error"}, {&ssl.set1_host, "SSL_set1_host"},
    {&ssl.ctrl, "SSL_ctrl"}, {&ssl.verify_result, "SSL_get_verify_result"}, {&ssl.param, "SSL_get0_param"}, {&ssl.param_ip, "X509_VERIFY_PARAM_set1_ip_asc"}, {&ssl.err_clear, "ERR_clear_error"}, {&ssl.set_verify, "SSL_set_verify"}, {&ssl.shutdown, "SSL_shutdown"}, {&ssl.set_alpn, "SSL_set_alpn_protos"}, {&ssl.err_last, "ERR_peek_last_error"}, {&ssl.err_text, "ERR_error_string_n"}, {&ssl.verify_text, "X509_verify_cert_error_string"}};
  for (size_t i = 0; i < sizeof need / sizeof *need; i++) { void *f = dlsym(l, need[i].name); if (!f) return "the OpenSSL of this machine is too old for wss://\n  fix: install version 1.1 or 3"; memcpy(need[i].to, &f, sizeof f); }
  void *c = ctx_new(method()); if (!c) return "OpenSSL gives no context";
  ctx_ctrl(c, 123, 0x0303, NULL); // TLS 1.2 or later
  ctx_ctrl(c, 33, 1 | 2, NULL);   // a write can be in parts, and go on from another place
  if (!ctx_paths(c)) return "OpenSSL does not find the certificates of this machine";
  ctx_verify(c, 1, NULL);
  signal(SIGPIPE, SIG_IGN); ssl.lib = l; ssl.ctx = c; return NULL;
}
// What OpenSSL has beside TLS.
static struct { void *(*cipher)(void), *(*ctx)(void), *(*md_ctx)(void), *(*sha)(void), *(*bio)(const void *, int), *(*priv)(void *, void *, void *, void *), *(*pub)(void *, void *, void *, void *), *(*key_ctx)(void *, void *);
  void (*ctx_free)(void *), (*md_free)(void *), (*bio_free)(void *), (*key_free)(void *), (*key_ctx_free)(void *);
  int (*init)(void *, void *, void *, const uint8_t *, const uint8_t *, int), (*ctrl)(void *, int, int, void *), (*update)(void *, uint8_t *, int *, const uint8_t *, int), (*final)(void *, uint8_t *, int *);
  int (*sign_init)(void *, void *, void *, void *, void *), (*sign)(void *, uint8_t *, size_t *, const uint8_t *, size_t), (*enc_init)(void *), (*key_ctrl)(void *, int, int, int, int, void *), (*enc)(void *, uint8_t *, size_t *, const uint8_t *, size_t); } ev;
static char crypto_no[200];
Str crypto_why(Ctx *c, int l) { (void)l; return copy_to(c->rg, (Str){crypto_no, (int64_t)strlen(crypto_no)}); }
static bool crypto_bad(const char *why) { if (!why) { unsigned long e = ssl.err_last(); ssl.err_text(e, crypto_no, sizeof crypto_no); ssl.err_clear(); } else snprintf(crypto_no, sizeof crypto_no, "%s", why); return false; }
static bool crypto_load(void) {
  *crypto_no = 0; if (ev.enc) return true;
  const char *no = tls_load(); if (no) return crypto_bad(no);
  struct { void *to; const char *name; } need[] = {{&ev.cipher, "EVP_chacha20_poly1305"}, {&ev.ctx, "EVP_CIPHER_CTX_new"}, {&ev.ctx_free, "EVP_CIPHER_CTX_free"}, {&ev.init, "EVP_CipherInit_ex"}, {&ev.ctrl, "EVP_CIPHER_CTX_ctrl"}, {&ev.update, "EVP_CipherUpdate"}, {&ev.final, "EVP_CipherFinal_ex"},
    {&ev.md_ctx, "EVP_MD_CTX_new"}, {&ev.md_free, "EVP_MD_CTX_free"}, {&ev.sha, "EVP_sha256"}, {&ev.bio, "BIO_new_mem_buf"}, {&ev.bio_free, "BIO_free_all"}, {&ev.priv, "PEM_read_bio_PrivateKey"}, {&ev.pub, "PEM_read_bio_PUBKEY"}, {&ev.key_free, "EVP_PKEY_free"},
    {&ev.key_ctx, "EVP_PKEY_CTX_new"}, {&ev.key_ctx_free, "EVP_PKEY_CTX_free"}, {&ev.sign_init, "EVP_DigestSignInit"}, {&ev.sign, "EVP_DigestSign"}, {&ev.enc_init, "EVP_PKEY_encrypt_init"}, {&ev.key_ctrl, "EVP_PKEY_CTX_ctrl"}, {&ev.enc, "EVP_PKEY_encrypt"}};
  for (size_t i = 0; i < sizeof need / sizeof *need; i++) { void *f = dlsym(ssl.lib, need[i].name); if (!f) { ev.enc = NULL; return crypto_bad("the OpenSSL of this machine is too old\n  fix: install version 1.1 or 3"); } memcpy(need[i].to, &f, sizeof f); }
  return true;
}
static bool sealing(Ctx *c, void *(*cipher)(void), Str b, Str key, Str nonce, Str with, bool seal, Str *out) { // the tag is at the end
  if ( b.n > INT32_MAX - 64 || with.n > INT32_MAX - 64) return crypto_bad("the text has less than 2 GB");
  if (!seal && b.n < 16) return false;
  int64_t n = seal ? b.n : b.n - 16; uint8_t *to = alloc(c, (size_t)n + 32); int k = 0, m = 0; void *x = ev.ctx();
  bool ok = x && ev.init(x, cipher(), NULL, NULL, NULL, seal) == 1 && (nonce.n == 12 || ev.ctrl(x, 9, (int)nonce.n, NULL) == 1) && ev.init(x, NULL, NULL, (const uint8_t *)key.p, (const uint8_t *)nonce.p, seal) == 1;
  if (ok && with.n) ok = ev.update(x, NULL, &k, (const uint8_t *)with.p, (int)with.n) == 1;
  if (ok && !seal) ok = ev.ctrl(x, 0x11, 16, (void *)(b.p + n)) == 1;
  k = 0; if (ok && n) ok = ev.update(x, to, &k, (const uint8_t *)b.p, (int)n) == 1;
  ok = ok && ev.final(x, to + k, &m) == 1;
  if (ok && seal) ok = ev.ctrl(x, 0x10, 16, to + n) == 1;
  if (x) ev.ctx_free(x);
  ssl.err_clear(); if (!ok) { memset(to, 0, (size_t)n); if (seal) crypto_bad("OpenSSL did not seal it"); return false; }
  *out = (Str){(char *)to, seal ? n + 16 : n}; return true;
}
bool aead(Ctx *c, Str b, Str key, Str nonce, Str with, bool seal, Str *out, int l) {
  (void)l; *out = S(""); if (!crypto_load()) return false;
  if (key.n != 32 || nonce.n != 12) return crypto_bad("the key has 32 bytes, and the nonce 12");
  return sealing(c, ev.cipher, b, key, nonce, with, seal, out);
}
bool gcm(Ctx *c, Str b, Str key, Str nonce, Str with, bool seal, Str *out, int l) {
  (void)l; *out = S(""); if (!crypto_load()) return false;
  if (nonce.n < 12 || nonce.n > 16) return crypto_bad("the nonce has 12 to 16 bytes");
  const char *name = key.n == 16 ? "EVP_aes_128_gcm" : key.n == 24 ? "EVP_aes_192_gcm" : key.n == 32 ? "EVP_aes_256_gcm" : NULL; if (!name) return crypto_bad("the key has 16, 24 or 32 bytes");
  void *(*cipher)(void), *f = dlsym(ssl.lib, name); if (!f) return crypto_bad("the OpenSSL of this machine has no AES-GCM"); memcpy(&cipher, &f, sizeof f);
  return sealing(c, cipher, b, key, nonce, with, seal, out);
}
bool rsa_open(Ctx *c, Str b, Str pem, Str *out, int l) { // what does not open gives no reason: only a bad key has one
  (void)l; *out = S(""); if (!crypto_load()) return false; if (pem.n > 1 << 20) return crypto_bad("this is no key");
  int (*init)(void *), (*open)(void *, uint8_t *, size_t *, const uint8_t *, size_t); void *f = dlsym(ssl.lib, "EVP_PKEY_decrypt_init"), *g = dlsym(ssl.lib, "EVP_PKEY_decrypt"); if (!f || !g) return crypto_bad("the OpenSSL of this machine is too old\n  fix: install version 1.1 or 3");
  memcpy(&init, &f, sizeof f); memcpy(&open, &g, sizeof g);
  ssl.err_clear(); void *io = ev.bio(pem.p, (int)pem.n), *key = io ? ev.priv(io, NULL, NULL, (void *)"") : NULL; if (io) ev.bio_free(io);
  if (!key) return crypto_bad(NULL);
  uint8_t o[2048]; size_t n = sizeof o; void *m = ev.key_ctx(key, NULL); bool set = m && init(m) == 1 && ev.key_ctrl(m, 6, -1, 0x1001, 4, NULL) > 0 && ev.key_ctrl(m, 6, -1, 0x1009, 0, ev.sha()) > 0;
  size_t need = 0; if (set && (open(m, NULL, &need, (const uint8_t *)b.p, (size_t)b.n) != 1 || need > sizeof o)) set = false;
  bool ok = set && open(m, o, &n, (const uint8_t *)b.p, (size_t)b.n) == 1;
  if (!set) crypto_bad("this is no RSA key that OpenSSL can open with"); else ssl.err_clear();
  if (m) ev.key_ctx_free(m);
  ev.key_free(key); if (ok) *out = bytes_of(c, o, (int64_t)n); memset(o, 0, sizeof o); return ok;
}
bool rsa(Ctx *c, Str b, Str pem, bool sign, Str *out, int l) {
  (void)l; *out = S(""); if (!crypto_load()) return false; if (pem.n > 1 << 20) return crypto_bad("this is no key");
  ssl.err_clear(); void *io = ev.bio(pem.p, (int)pem.n), *key = io ? (sign ? ev.priv : ev.pub)(io, NULL, NULL, (void *)"") : NULL; if (io) ev.bio_free(io);
  if (!key) return crypto_bad(NULL);
  uint8_t o[2048]; size_t n = sizeof o; bool ok;
  if (sign) { void *m = ev.md_ctx(); ok = m && ev.sign_init(m, NULL, ev.sha(), NULL, key) == 1 && ev.sign(m, o, &n, (const uint8_t *)b.p, (size_t)b.n) == 1; if (m) ev.md_free(m); }
  else { void *m = ev.key_ctx(key, NULL); ok = m && ev.enc_init(m) == 1 && ev.key_ctrl(m, 6, -1, 0x1001, 4, NULL) > 0 && ev.enc(m, o, &n, (const uint8_t *)b.p, (size_t)b.n) == 1; if (m) ev.key_ctx_free(m); }
  ev.key_free(key); if (!ok) return crypto_bad(NULL);
  *out = bytes_of(c, o, (int64_t)n); return true;
}
// As `recv` and `send` do: how many bytes, 0 at the end, or -1 with `errno`, where EAGAIN says that there is nothing now.
static ssize_t tls_said(void *t, int k, short *wants) {
  int e = ssl.get_error(t, k);
  if (e == 2 || e == 3) { *wants = e == 2 ? POLLIN : POLLOUT; errno = EAGAIN; return -1; }
  if (e == 6) return 0;
  if (e != 5 || !errno) errno = ECONNRESET;
  return -1;
}
static ssize_t net_recv(char *p, size_t n, int flags) {
  if (!on->tls) return recv(sock, p, n, flags);
  short w; errno = 0; ssl.err_clear(); int k = ssl.read(on->tls, p, n > 1 << 30 ? 1 << 30 : (int)n); return k > 0 ? k : tls_said(on->tls, k, &w);
}
static ssize_t net_send(const char *p, size_t n, int flags) {
  if (!on->tls) return send(sock, p, n, flags | MSG_NOSIGNAL);
  for (;;) {
    short w = 0; errno = 0; ssl.err_clear(); int k = ssl.write(on->tls, p, n > 1 << 30 ? 1 << 30 : (int)n); if (k > 0) return k;
    ssize_t r = tls_said(on->tls, k, &w); if (r == 0) { errno = EPIPE; return -1; }
    if (errno != EAGAIN || flags & MSG_DONTWAIT) return -1;
    struct pollfd f = {sock, w, 0}; poll(&f, 1, 1000);
  }
}
static void line_close(void) { if (on->tls) ssl.free_(on->tls); on->tls = NULL; if (sock >= 0) close(sock); sock = -1; }
static void *tls_for(int fd, const char *host, bool check) {
  void *t = ssl.new_(ssl.ctx); if (!t) return NULL;
  unsigned char ip[16]; bool number = inet_pton(AF_INET, host, ip) == 1 || inet_pton(AF_INET6, host, ip) == 1;
  if (!check) ssl.set_verify(t, 0, NULL);
  bool ok = number ? !check || ssl.param_ip(ssl.param(t), host) : (!check || ssl.set1_host(t, host)) && ssl.ctrl(t, 55, 0, (void *)host);
  ssl.err_clear(); errno = 0; if (ok && ssl.set_fd(t, fd)) return t;
  ssl.free_(t); return NULL;
}
static void tls_why(void *t, int no, char *why, size_t n) {
  long v = ssl.verify_result(t); unsigned long e = ssl.err_last();
  if (v) snprintf(why, n, "its certificate is not valid here: %s\n  fix: for a certificate of your own, name its authority in SSL_CERT_FILE", ssl.verify_text(v)); else if (e) ssl.err_text(e, why, n); else snprintf(why, n, "%s", no && no != EAGAIN ? strerror(no) : "it did not answer in time");
}
static bool tls_begin(const char *host) {
  const char *no = tls_load(); if (no) { fprintf(stderr, "%s\n", no); return false; }
  void *t = on->tls = tls_for(sock, host, true); if (!t) return false;
  if (ssl.connect(t) == 1) return true;
  char why[200]; tls_why(t, errno, why, sizeof why); fprintf(stderr, "no TLS with %s: %s\n", host, why); return false;
}
static uint64_t mask_state;

static void logs_write(void);
static bool flush(void) {
  logs_write(); // what is told to anybody is on the disk
  if (shown.n) show();
  while (tx_sent < tx.n) {
    ssize_t k = net_send(tx.p + tx_sent, tx.n - tx_sent, 0);
    if (k < 0) { if (errno == EINTR) continue; return false; }
    tx_sent += (size_t)k;
  }
  tx.n = tx_sent = 0;
  return true;
}
static size_t frame_begin(void) { buf_need(&tx, 14); size_t at = tx.n; frame_at = at; frame_open = true; tx.n += 14; return at; }
static void frame_end(size_t at, int op) {
  frame_open = false;
  size_t n = tx.n - at - 14; unsigned char *b = (unsigned char *)tx.p + at;
  mask_state = mask_state * 6364136223846793005ull + rnd();
  uint32_t mask = (uint32_t)(mask_state >> 32); unsigned char h[14]; int k = 0;
  h[k++] = (unsigned char)(0x80 | op);
  if (n < 126) h[k++] = (unsigned char)(0x80 | n);
  else if (n < 65536) { h[k++] = 0x80 | 126; h[k++] = (unsigned char)(n >> 8); h[k++] = (unsigned char)n; }
  else { h[k++] = 0x80 | 127; for (int i = 7; i >= 0; i--) h[k++] = (unsigned char)((uint64_t)n >> (8 * i)); }
  memcpy(h + k, &mask, 4); k += 4;
  unsigned char *body = b + 14; size_t i = 0; uint64_t m8 = (uint64_t)mask << 32 | mask;
  for (; i + 8 <= n; i += 8) { uint64_t v; memcpy(&v, body + i, 8); v ^= m8; memcpy(body + i, &v, 8); }
  for (; i < n; i++) body[i] ^= ((unsigned char *)&mask)[i & 3];
  size_t gap = 14 - (size_t)k;                    // the header is shorter than its place
  if (gap) memmove(b + k, body, n);
  memcpy(b, h, (size_t)k); tx.n -= gap;
}
static void send_text(const char *s, size_t n) { size_t at = frame_begin(); put_raw(&tx, s, n); frame_end(at, 1); }

// ───────────────────────── calls we make
Str json_over(Ctx *c, Str top, Str base, int l);
static Str given_beside(Ctx *c, Invocation *v);
// Who observes an event, and what it asked for. With `joins`, the engine hears that it is there when that has run.
typedef struct Seeker { struct Seeker *next; Str id, args, to, when; Buf ack, later; enum { OB_THERE, OB_JOINING, OB_GONE } is; bool seen; } Seeker;
typedef struct Fn { struct Fn *more; Str given; const Function *f; Conn *conn; int observers; bool local; int64_t cost; Seeker *seekers; char pub[37]; } Fn; // `local`: the engine lets this program call it by itself, and nobody observes it
static Fn *find(Str id); static void call_here(Fn *t, int32_t slot, Str data, Str trace); static Fn *to_here; static int32_t last_slot;
struct Invocation { Buf marks, shown; struct Mail *boxes; Str wrong; Fiber *rests, *after; Region late; Conn *conn; Str given; char fx[36], made[55]; bool held, copies, stays, own; Seeker *seeker; Fn *timed; int32_t slot; uint32_t gen; Region rg; Task *tasks; char id[36]; bool answers, answered, traced; char span[16], parent[16]; int64_t began; Stream *streams; Str trace, caller, meta, bag, act; int64_t depth; const Function *f; uint64_t seq; Invocation *prev, *next; Str data; };
typedef struct { Fiber *waiter; bool done, used; uint32_t gen; Reply r; Invocation *inv; uint64_t seq; int64_t until; int32_t next_free; Str fid; int32_t twins, twin_of; uint32_t twin_gen; } Slot;
static Slot *slots; static int32_t slots_n, slots_cap, slot_free = -1;
static uint64_t id_secret; static int64_t call_limit = 30000;
static Invocation *oldest, *newest; static uint64_t seq = 1;
// What it sees of a table stays until it is over.
static Region *room_of(Invocation *v, Region *rg) { return v->rests ? &v->late : rg; }
static Fiber *resting, **resting_end = &resting;
static bool in_turn(void) { return running && running->of && !looked_in && !frame_open && !test_run; }
static bool kept_back(Fiber *f) { Invocation *v = f->of; if (!v->rests) return false; Fiber **at = &v->after; while (*at) at = &(*at)->next; f->next = NULL; *at = f; return true; }
static Buf answer; // of a function that waited: other frames are written meanwhile
static void rest(int s, siginfo_t *i, void *u) {
  (void)s; (void)i; char here; if (!in_turn() || &here < running->stack + GUARD + SOFT + 65536 || !in_program(u) || half) return;
  Fiber *f = running; Ctx *c = cur; Invocation *v = f->of; int was = waited, no = errno;
  Buf text = scratch, out = answer; const Under *with = under; bool same = shared;
  scratch = answer = (Buf){0}; under = NULL; shared = false;
  v->rests = f; f->next = NULL; *resting_end = f; resting_end = &f->next;
  if (f->timed) f->ns += mono() - slice_at;
  iii_switch(&f->sp, main_sp);
  free(scratch.p); free(answer.p); scratch = text; answer = out; under = with; shared = same;
  cur = c; waited = was; seen_turn = turn; errno = no;
}
// The one that rests the longest goes on, and behind it what else of its call wanted to.
static bool rested(void) {
  Fiber *f = resting; if (!f) return false;
  if (!(resting = f->next)) resting_end = &resting;
  Invocation *v = f->of; v->rests = NULL; f->woken = false; wake(f);
  for (Fiber *g = v->after, *n; g; g = n) { n = g->next; if (g == f) continue; g->woken = false; wake(g); }
  v->after = NULL; return true;
}
static void joins(Invocation *v) { v->seq = seq++; v->prev = newest; if (newest) newest->next = v; else oldest = v; newest = v; }

static Str part_of(Str o, const char *key) { // of a JSON object
  static Region none; In in = {o.p, o.p + o.n, &none, NULL, 0}; Str k, v; Str want = {key, (int64_t)strlen(key)};
  if (take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':') || !get_skip(&in, &v)) break; if (str_eq(k, want)) return v; } while (take(&in, ','));
  return (Str){0};
}
const Under *under; static bool alone, limited; // `limited`: III_FX says what this program may touch, and the engine looks at each call
Str call_caller(Ctx *c) { return c->inv->caller; }
// The engine says through which observer a call came; a worker that calls can't.
bool call_observer(Ctx *c, Str *out) { Str by = part_of(c->inv->act, "observer_id"); In in = {by.p, by.p + by.n, c->rg, NULL, 0}; return by.n && get_str(&in, out); }
static int hex2(const char *p) { int v = 0; for (int i = 0; i < 2; i++) { char ch = p[i]; int d = ch >= '0' && ch <= '9' ? ch - '0' : (ch | 32) >= 'a' && (ch | 32) <= 'f' ? (ch | 32) - 'a' + 10 : -1; if (d < 0) return -1; v = v * 16 + d; } return v; }
// W3C baggage, `a=1,b=two%20words;property`: it goes along with every call that follows from this one.
static bool bag_next(Str *rest, Str *key, Str *value) {
  const char *p = rest->p, *e = p + rest->n; while (p < e && (*p == ',' || *p == ' ' || *p == '\t')) p++;
  if (p >= e) return false;
  const char *end = memchr(p, ',', (size_t)(e - p)); if (!end) end = e;
  const char *eq = memchr(p, '=', (size_t)(end - p)), *stop = memchr(p, ';', (size_t)(end - p)); if (!stop) stop = end; if (!eq || eq > stop) eq = stop;
  const char *k = eq, *v = eq < stop ? eq + 1 : eq; while (k > p && (k[-1] == ' ' || k[-1] == '\t')) k--;
  while (v < stop && (*v == ' ' || *v == '\t')) v++; while (stop > v && (stop[-1] == ' ' || stop[-1] == '\t')) stop--;
  *key = (Str){p, k - p}; *value = (Str){v, stop - v}; *rest = (Str){end, e - end}; return true;
}
bool call_baggage(Ctx *c, Str key, Str *out) {
  Str rest = c->bag.n ? c->bag : c->inv->bag, k, v;
  while (bag_next(&rest, &k, &v)) if (str_eq(k, key)) {
    char *q = alloc(c, (size_t)v.n + 1); int64_t n = 0;
    for (int64_t i = 0; i < v.n; i++) { int x; if (v.p[i] == '%' && i + 2 < v.n && (x = hex2(v.p + i + 1)) >= 0) { q[n++] = (char)x; i += 2; } else q[n++] = v.p[i]; }
    Str t = {q, n}; if (!bytes_text(c, t, out, 0)) *out = v; return true;
  }
  return false;
}
static void bag_put(Buf *b, Str bag, Str more) { // `more`: an object of texts, which take the place of what has their name; null takes it out
  static Region none; Str k, v, rest = bag; bool first = !b->n;
  while (bag_next(&rest, &k, &v)) {
    bool gone = false; Str n, x; In in = {more.p, more.p + more.n, &none, NULL, 0};
    if (more.n && take(&in, '{') && !take(&in, '}')) do { if (!get_str(&in, &n) || !take(&in, ':') || !get_skip(&in, &x)) break; gone |= str_eq(n, k); } while (take(&in, ','));
    if (gone) continue;
    if (!first) put_c(b, ','); first = false; put_raw(b, k.p, (size_t)k.n); put_c(b, '='); put_raw(b, v.p, (size_t)v.n);
  }
  In in = {more.p, more.p + more.n, &none, NULL, 0}; Str n, x;
  if (more.n && take(&in, '{') && !take(&in, '}')) do {
    if (!get_str(&in, &n) || !take(&in, ':')) break;
    if (get_null(&in)) continue;
    ws(&in); if (in.p < in.e && *in.p == '"') { if (!get_str(&in, &x)) break; } else if (!get_skip(&in, &x)) break;
    if (!first) put_c(b, ','); first = false; put_raw(b, n.p, (size_t)n.n); put_c(b, '=');
    for (int64_t i = 0; i < x.n; i++) { uint8_t ch = (uint8_t)x.p[i]; if (ch > 32 && ch < 127 && !memchr("\",;\\%", ch, 5)) put_c(b, (char)ch); else { static const char hex[] = "0123456789ABCDEF"; put_c(b, '%'); put_c(b, hex[ch >> 4]); put_c(b, hex[ch & 15]); } }
  } while (take(&in, ','));
  region_drop(&none);
}
Str call_metadata(Ctx *c) { return c->inv->meta; }
// Who makes a call: this handler, and one level up who called it. And how many observers led to here, so that a circle of them ends.
static Str call_bag; static Str call_trace; // of the call that is being written: the trace it starts
static void who(Ctx *c) {
  Invocation *v = c->inv; Str bag = c->bag.n ? c->bag : v->bag;
  if (call_trace.n == 55 || call_trace.n == 32) bag = (Str){0}; // a trace of its own has only what is given to it
  if (call_trace.n == 55) { put_lit(&tx, ",\"traceparent\":"); put_str(&tx, call_trace); call_trace.n = 0; }
  else if (call_trace.n == 32) { put_lit(&tx, ",\"traceparent\":\"00-"); put_raw(&tx, call_trace.p, 32); put_c(&tx, '-'); put_raw(&tx, call_trace.p, 16); put_lit(&tx, "-01\""); call_trace.n = 0; }
  else if (v->trace.n) { put_lit(&tx, ",\"traceparent\":\""); put_raw(&tx, v->trace.p, (size_t)v->trace.n); put_c(&tx, '"'); }
  if (call_bag.n) { static Buf b; b.n = 0; bag_put(&b, bag, call_bag); call_bag.n = 0; if (b.n) { put_lit(&tx, ",\"baggage\":"); put_str(&tx, (Str){b.p, (int64_t)b.n}); } }
  else if (bag.n > 1) { put_lit(&tx, ",\"baggage\":"); put_str(&tx, bag); }
  put_lit(&tx, ",\"caller\":{\"function_id\":\""); put_raw(&tx, v->f->id, strlen(v->f->id)); put_lit(&tx, "\",\"invocation_id\":\""); put_raw(&tx, v->id, 36); put_c(&tx, '"');
  if (v->caller.n) {
    static const char *const keys[] = {"worker_id", "worker_name", "function_id", "invocation_id"}; bool first = true;
    put_lit(&tx, ",\"parent\":{");
    for (int i = 0; i < 4; i++) { Str x = part_of(v->caller, keys[i]); if (!x.n) continue; if (!first) put_c(&tx, ','); first = false; put_c(&tx, '"'); put_raw(&tx, keys[i], strlen(keys[i])); put_lit(&tx, "\":"); put_raw(&tx, x.p, (size_t)x.n); }
    put_c(&tx, '}');
  }
  put_c(&tx, '}');
  if (v->depth) { put_lit(&tx, ",\"observe_depth\":"); put_int(&tx, v->depth); }
  // Whoever called this may touch only so much, and that holds for what is called from here too.
  if (v->held) { put_lit(&tx, ",\"fx_context\":\""); put_raw(&tx, v->fx, 36); put_c(&tx, '"'); }
}
// The same read, asked again before anything new came in: nobody can tell one answer from two, so it goes out once. What is
// on its way is forgotten when this process hears something, and when it asks for anything that is not such a read.
bool shared; static bool share; static Ctx *share_ctx; static size_t share_data; static Str share_id;
typedef struct { uint64_t moment, hash; int32_t slot; uint32_t gen; Str data; } Sent;
static Sent on_way[512];
static bool twin(Ctx *c, int32_t s, Str data) {
  if (data.n > 512) return false;
  uint64_t h = hash_seed; for (int64_t i = 0; i < share_id.n; i++) h = (h ^ (uint8_t)share_id.p[i]) * 1099511628211u;
  for (int64_t i = 0; i < data.n; i++) h = (h ^ (uint8_t)data.p[i]) * 1099511628211u;
  Sent *k = &on_way[(h ^ h >> 32) % 512];
  if (k->moment == moment && k->hash == h) {
    Slot *of = &slots[k->slot], *q = &slots[s];
    if (of->used && !of->done && of->gen == k->gen && of->inv == c->inv && of->seq == c->inv->seq && str_eq(of->fid, share_id) && str_eq(k->data, data)) { q->twin_of = k->slot + 1; q->twin_gen = k->gen; q->twins = of->twins; of->twins = s + 1; return true; }
  }
  slots[s].fid = share_id; char *own = region_alloc(&c->inv->rg, (size_t)data.n + 1); memcpy(own, data.p, (size_t)data.n);
  *k = (Sent){moment, h, s, slots[s].gen, {own, data.n}}; return false;
}
// What the engine has itself is in `default`, and the rest where this worker is. Nothing to say when that is the same.
static bool of_engine(Str id) { return (id.n > 8 && !memcmp(id.p, "engine::", 8)) || (id.n > 15 && !memcmp(id.p, "configuration::", 15)); }
static Str own_space(void) { static Str own = {NULL, 0}; if (!own.p) { const char *s = getenv("III_NAMESPACE"); own = s && *s && strcmp(s, "default") ? (Str){s, (int64_t)strlen(s)} : S(""); } return own; }
static void put_space(Buf *b, Str id, Str said) {
  Str own = own_space(); if (!said.n && own.n) said = of_engine(id) ? S("default") : own;
  if (said.n) { put_lit(b, ",\"namespace\":"); put_str(b, said); }
}
size_t call_begin(Ctx *c, Str fid, Pending *p) {
  const Under *u = under; under = NULL; alone = u && u->alone;
  share = shared && !u; shared = false; share_id = fid; share_ctx = c; if (!share) moment++;
  int32_t s = slot_free;
  if (s >= 0) slot_free = slots[s].next_free;
  else {
    if (slots_n == slots_cap) { slots_cap = slots_cap ? slots_cap * 2 : 256; slots = realloc(slots, sizeof(Slot) * (size_t)slots_cap); memset(slots + slots_n, 0, sizeof(Slot) * (size_t)(slots_cap - slots_n)); }
    s = slots_n++;
  }
  Slot *q = &slots[s]; uint32_t gen = q->gen + 1;
  *q = (Slot){.used = true, .gen = gen, .inv = c->inv, .seq = c->inv->seq, .until = tick_ms() + (u && u->timeout > 0 ? u->timeout : call_limit)};
  p->slot = last_slot = s;
  if (parts_n > 1 && !u && !limited && !c->inv->held && (to_here = find(fid)) && to_here->local) { frame_at = tx.n; frame_open = true; return tx.n; } // only the arguments are written, and `call_end` takes them
  to_here = NULL;
  size_t at = frame_begin(); char id[36];
  uuid_write(id, (uint64_t)(uint32_t)s << 32 | (gen & 0xffff) << 16 | (id_secret & 0xffff), id_secret);
  put_lit(&tx, "{\"type\":\"invokefunction\",");
  if (alone) put_lit(&tx, "\"action\":{\"type\":\"void\"},"); else { put_lit(&tx, "\"invocation_id\":\""); put_raw(&tx, id, 36); put_lit(&tx, "\","); }
  put_lit(&tx, "\"function_id\":\""); put_raw(&tx, fid.p, (size_t)fid.n); put_c(&tx, '"');
  put_space(&tx, fid, u ? u->space : S(""));
  if (u) {
    if (u->queued) { put_lit(&tx, ",\"action\":{\"type\":\"enqueue\",\"queue\":"); put_str(&tx, u->queue); put_c(&tx, '}'); }
    if (u->metadata.n) { put_lit(&tx, ",\"metadata\":"); put_raw(&tx, u->metadata.p, (size_t)u->metadata.n); }
    if (u->through.n) { put_lit(&tx, ",\"activation\":{\"observer_id\":"); put_str(&tx, u->through); put_c(&tx, '}'); }
    call_trace = u->trace; call_bag = u->bag;
  }
  who(c); put_lit(&tx, ",\"data\":"); share_data = tx.n;
  return at;
}
void call_end(size_t at) {
  if (!to_here && share && twin(share_ctx, last_slot, (Str){tx.p + share_data, (int64_t)(tx.n - share_data)})) { tx.n = at; frame_open = false; return; }
  if (!to_here) { put_c(&tx, '}'); frame_end(at, 1); if (alone) { slots[last_slot].done = true; slots[last_slot].r = (Reply){.ok = true, .value = S("null")}; } return; }
  Str data = {tx.p + at, (int64_t)(tx.n - at)}; tx.n = at; frame_open = false; Fn *t = to_here; to_here = NULL;
  call_here(t, last_slot, data, slots[last_slot].inv->trace);
}
Reply call_wait(Ctx *c, Pending p) {
  slots[p.slot].waiter = c->fiber;
  while (!slots[p.slot].done) park();
  Reply r = slots[p.slot].r; slots[p.slot].used = false;
  slots[p.slot].next_free = slot_free; slot_free = p.slot;
  return r;
}
_Noreturn void reply_fail(Ctx *c, Reply r) { if (frame_open) { tx.n = frame_at; frame_open = false; } c->fail_code = r.code; c->fail_msg = r.msg; c->of_call = true; LEAP(c->catch, 1); }
// The invocation that made the call can be over: it failed, and nobody waits for this answer.
static bool left(Slot *q) { if (q->inv->seq == q->seq) return false; q->used = false; q->next_free = slot_free; slot_free = (int32_t)(q - slots); return true; }
static void settle(Slot *q, Reply r) { q->r = r; q->done = true; if (q->waiter) { wake(q->waiter); q->waiter = NULL; } }
static Str copy_to(Region *rg, Str s) { if (!s.n) return s; char *o = region_alloc(rg, (size_t)s.n); memcpy(o, s.p, (size_t)s.n); return (Str){o, s.n}; }
static void slot_done(Slot *q, Str result, Str error);
static void answered(Str id, Str result, Str error) {
  if (id.n != 36) return;
  int hi = hex4(id.p), lo = hex4(id.p + 4), gen = hex4(id.p + 9);
  if (hi < 0 || lo < 0) return;
  int32_t s = (int32_t)((uint32_t)hi << 16 | (uint32_t)lo);
  if (s < 0 || s >= slots_n || !slots[s].used || slots[s].done || (int)(slots[s].gen & 0xffff) != gen) return; // too late, nobody waits
  slot_done(&slots[s], result, error);
}
static void slot_done(Slot *q, Str result, Str error) {
  int32_t me = (int32_t)(q - slots) + 1; uint32_t gen = q->gen;
  for (int32_t t = q->twins, next; t; t = next) { Slot *w = &slots[t - 1]; if (!w->used || w->twin_of != me || w->twin_gen != gen) break; next = w->twins; w->twins = 0; if (!w->done) slot_done(w, result, error); }
  if (left(q)) return;
  Region *rg = room_of(q->inv, q->waiter ? q->waiter->ctx.rg : &q->inv->rg); Reply r = {.ok = !error.n};
  if (r.ok) r.value = result.n ? copy_to(rg, result) : S("null");
  else {
    Str text = copy_to(rg, error), key; In in = {text.p, text.p + text.n, rg, NULL, 0};
    r.code = S("invocation_failed"); r.msg = S("");
    if (take(&in, '{')) do {
      if (!get_str(&in, &key) || !take(&in, ':')) break;
      if (str_eq(key, S("code"))) { if (!get_str(&in, &r.code)) break; }
      else if (str_eq(key, S("message"))) { if (!get_str(&in, &r.msg)) break; }
      else if (str_eq(key, S("details"))) { if (!get_skip(&in, &r.details)) break; }
      else if (!get_skip(&in, NULL)) break;
    } while (take(&in, ','));
  }
  settle(q, r);
}

// ───────────────────────── many at once
typedef struct { Fiber *parent; void (*f)(Ctx *, void *, int64_t); void *env; int64_t next, n, live; Ctx *up; bool failed; Str code, msg; bool waiting; int32_t err; void *errv; int64_t at; } Each;
static void each_body(Fiber *f) {
  Each *a = f->arg; void *land[LAND]; Ctx *c = &f->ctx;
  *c = (Ctx){.rg = a->up->rg, .inv = a->up->inv, .fiber = f, .catch = land, .bag = a->up->bag}; cur = c;
  while (!a->failed && a->next < a->n) {
    volatile int64_t i = a->next++;
    if (MARK(land)) { if (!a->failed || i < a->at) { a->failed = true; a->at = i; a->err = 0; a->code = c->fail_code; a->msg = c->fail_msg; } step_keep(c, a->up->rg); if (c->clean) clean_to(c, NULL); break; }
    a->f(c, a->env, i); if (c->clean) clean_to(c, NULL);
    if (c->err) { if (!a->failed || i < a->at) { a->failed = true; a->at = i; a->err = c->err; a->errv = c->errv; } break; }
  }
  if (c->inv->tasks) tasks_of(c, NULL);
  if (--a->live == 0 && a->waiting) { a->waiting = false; wake(a->parent); }
}
void each(Ctx *c, int64_t n, int width, void (*f)(Ctx *, void *, int64_t), void *env) {
  if (n <= 0) return;
  Each a = {.parent = c->fiber, .f = f, .env = env, .n = n, .up = c, .live = n < width ? n : width};
  for (int64_t k = a.live; k > 0; k--) wake(fiber_of(c->inv, each_body, &a));
  a.waiting = true;
  while (a.live) park();
  if (a.failed && !a.err) iii_fail(c, a.code, a.msg);
  c->err = a.err; c->errv = a.errv;
}

static void job_run(Ctx *c, void *jobs, int64_t i) { Job *j = (Job *)jobs + i; j->f(c, j->env, 0); j->err = c->err; j->errv = c->errv; c->err = 0; }
void together(Ctx *c, int64_t n, Job *jobs) { each(c, n, (int)n, job_run, jobs); }

// The same, by a name as it is written, with its quotes.
static Str part_raw(Str o, Str name) {
  static Region none; In in = {o.p, o.p + o.n, &none, NULL, 0}; Str k, v;
  if (take(&in, '{')) do { ws(&in); const char *at = in.p; if (!get_str(&in, &k)) break; Str n = {at, in.p - at}; if (!take(&in, ':') || !get_skip(&in, &v)) break; if (str_eq(n, name)) return v; } while (take(&in, ','));
  return (Str){0};
}
static Str inside(Str v) { return v.n > 1 && *v.p == '"' ? (Str){v.p + 1, v.n - 2} : v; }
Str json_pretty(Ctx *c, Str t, int l) {
  (void)l; Buf b = {0}; int deep = 0; bool in_text = false;
  for (int64_t i = 0; i < t.n; i++) {
    char ch = t.p[i];
    if (in_text) { put_c(&b, ch); if (ch == '\\' && i + 1 < t.n) put_c(&b, t.p[++i]); else if (ch == '"') in_text = false; continue; }
    if (ch == ' ' || ch == '\n' || ch == '\t' || ch == '\r') continue;
    bool open = ch == '{' || ch == '[', shut = ch == '}' || ch == ']';
    if (shut && b.n && b.p[b.n - 1] != '{' && b.p[b.n - 1] != '[') { put_c(&b, '\n'); for (int k = 0; k < deep - 1; k++) put_lit(&b, "  "); }
    if (shut) deep--;
    if (b.n && !shut && (b.p[b.n - 1] == '{' || b.p[b.n - 1] == '[' )) { put_c(&b, '\n'); for (int k = 0; k < deep; k++) put_lit(&b, "  "); }
    put_c(&b, ch); if (open) deep++; else if (ch == '"') in_text = true; else if (ch == ':') put_c(&b, ' ');
    else if (ch == ',') { put_c(&b, '\n'); for (int k = 0; k < deep; k++) put_lit(&b, "  "); }
  }
  Str out = str_of_buf(c, b.p, b.n); free(b.p); return out;
}
static Str inside_of(Str o, const char *key) { return inside(part_of(o, key)); }
// ───────────────────────── tasks, clean-ups, repeats and naps
struct Task { Task *next; Fiber *by; void (*f)(Ctx *, void *, int64_t); void *env; Ctx *up; Fiber *waiter; bool done, joined, failed, quiet; Fiber *held; Stream *stream; int32_t err; void *errv; Str code, msg; };
static void tasks_of(Ctx *c, Task *until);
// "the test threw TooFew {"left":1}"
static void threw(Ctx *c, const Part *part, const char *who) {
  static Buf e; e.n = 0; part->write_error(c, &e); put_c(&e, 0); Str o = {e.p + 9, e.n - 10}, m = inside_of(o, "message"), d = part_of(o, "details");
  fprintf(stderr, "%s threw %.*s%s%.*s\n", who, (int)m.n, m.p, d.n ? " " : "", (int)d.n, d.p);
}
static void observer_end(Ctx *c, bool failed) {
  if (failed) fprintf(stderr, "an observer failed: %.*s: %.*s\n", (int)c->fail_code.n, c->fail_code.p, (int)c->fail_msg.n, c->fail_msg.p);
  else if (c->err) threw(c, on->part, "an observer");
}
static void task_begin(Task *t) { if (t->held) { Fiber *f = t->held; t->held = NULL; wake(f); } }
void task_quiet(Task *t) { t->quiet = t->joined = true; task_begin(t); }
static void stream_end(Ctx *c, Task *t), streams_end(Invocation *v), streams_cut(Invocation *v); static void stream_drop(Task *t, Fiber *by);
static void task_body(Fiber *f) {
  Task *t = f->arg; void *land[LAND]; Ctx *c = &f->ctx;
  *c = (Ctx){.rg = &t->up->inv->rg, .inv = t->up->inv, .fiber = f, .catch = land, .out = t->stream, .bag = t->up->bag}; cur = c;
  if (MARK(land)) { step_keep(c, &c->inv->rg); t->failed = true; t->code = c->fail_code; t->msg = c->fail_msg; }
  else { t->f(c, t->env, 0); t->err = c->err; t->errv = c->errv; }
  if (c->clean) clean_to(c, NULL);
  if (t->quiet) observer_end(c, t->failed);
  if (t->stream) stream_end(c, t);
  tasks_of(c, NULL); t->done = true; if (t->waiter) { wake(t->waiter); t->waiter = NULL; }
}
static Str next_bag; // of the task or the call apart that starts next
void task_bag(Ctx *c, Str more) {
  static Buf b; b.n = 0; bag_put(&b, c->bag.n ? c->bag : c->inv->bag, more); if (!b.n) put_c(&b, ','); // nothing in it, and not that of the call
  next_bag = copy_to(&c->inv->rg, (Str){b.p, (int64_t)b.n});
}
static Str bag_taken(Ctx *c) { Str b = next_bag.n ? next_bag : c->bag; next_bag = (Str){0}; return b; }
Task *task_start(Ctx *c, void (*f)(Ctx *, void *, int64_t), void *env) {
  Task *t = alloc(c, sizeof *t); Ctx *up = alloc(c, sizeof *up); up->inv = c->inv; up->bag = bag_taken(c);
  *t = (Task){.by = c->fiber, .f = f, .env = env, .up = up, .next = c->inv->tasks}; c->inv->tasks = t;
  Fiber *f_ = fiber_of(c->inv, task_body, t); Conn *o = c->inv->conn;
  // In `start` it begins when others can call this worker, or when `start` waits for it.
  if (o && o->begun == 1 && c->inv->f == o->part->start) t->held = f_; else wake(f_);
  return t;
}
static void task_wait(Ctx *c, Task *t) { task_begin(t); if (t->stream) stream_drop(t, c->fiber); while (!t->done) { Fiber *other = t->waiter; t->waiter = c->fiber; park(); if (other) wake(other); } }
void *task_join(Ctx *c, Task *t) {
  task_wait(c, t);
  t->joined = true;
  if (t->failed) iii_fail(c, t->code, t->msg);
  c->err = t->err; c->errv = t->errv; return t->env;
}
// Those that this fiber started, down to `until`. They can use what is about to be given back.
static void tasks_of(Ctx *c, Task *until) { for (Task *t = c->inv->tasks; t && t != until; t = t->next) if (t->by == c->fiber) task_wait(c, t); }
static void tasks_wait(Ctx *c) { for (Task *t; (t = c->inv->tasks);) { c->inv->tasks = t->next; task_wait(c, t); } }
static bool life_goes_on(Ctx *c);
// A call ends after all that it started. What nobody joined and went wrong is its own failure.
void tasks_end(Ctx *c) {
  c->fail_code = (Str){0}; // one that was caught is none
  if (c->inv->tasks && life_goes_on(c)) return;
  while (c->inv->tasks) {
    Task *t = c->inv->tasks; task_wait(c, t); c->inv->tasks = t->next;
    if (t->joined || c->err) continue;
    if (t->failed) iii_fail(c, t->code, t->msg);
    if (t->err) iii_fail(c, S("task_failed"), S("a task that nobody joined threw an error"));
  }
}
struct Clean { Clean *up; Task *tasks; void (*f)(Ctx *, void *, int64_t); void *env; };
void clean_later(Ctx *c, void (*f)(Ctx *, void *, int64_t), void *env) { Clean *k = alloc(c, sizeof *k); *k = (Clean){c->clean, c->inv->tasks, f, env}; c->clean = k; }
static NOINLINE void clean_one(Ctx *c, Clean *k) {
  void *land[LAND], **volatile was = c->catch;
  Region *volatile rg = c->rg;
  if (MARK(land)) { c->fiber->cleans--; step_keep(c, rg); fprintf(stderr, "a clean-up failed: %.*s: %.*s\n", (int)c->fail_code.n, c->fail_code.p, (int)c->fail_msg.n, c->fail_msg.p); }
  else { c->catch = land; c->fiber->cleans++; k->f(c, k->env, 0); c->fiber->cleans--; }
  c->catch = was;
}
void clean_to(Ctx *c, Clean *to) {
  int32_t err = c->err; void *errv = c->errv; Str code = c->fail_code, msg = c->fail_msg; cur = c;
  while (c->clean != to) { Clean *k = c->clean; tasks_of(c, k->tasks); c->clean = k->up; c->err = 0; clean_one(c, k); }
  c->err = err; c->errv = errv; c->fail_code = code; c->fail_msg = msg;
}
// An observer of a function, for as long as the function that asked for it runs. The engine calls it by an id of its own,
// and each call of it runs beside that function, with memory of its own.
typedef struct Watch { struct Watch *next; Conn *conn; Ctx *up; Fiber *waiter; const char *source; void (*f)(Ctx *, void *, int64_t); bool (*load)(In *, void *); void *env; size_t size; void (*save)(Buf *, void *); int running; bool on, over; Str why; char id[37], fid[96]; } Watch;
static Watch *watches;
typedef struct { Region rg; Watch *w; Str data; char id[36]; } Heard;
static void watch_say(Watch *w) {
  size_t at = frame_begin(); put_lit(&tx, "{\"type\":\"registerfunction\",\"id\":"); put_str(&tx, (Str){w->fid, (int64_t)strlen(w->fid)}); put_lit(&tx, ",\"description\":\"Observes for one call\",\"publication_id\":\""); char pub[36]; uuid_write(pub, rnd(), rnd()); put_raw(&tx, pub, 36); put_lit(&tx, "\"}"); frame_end(at, 1);
  at = frame_begin(); if (w->save) put_lit(&tx, "{\"type\":\"with\",\"id\":\""); else put_lit(&tx, "{\"type\":\"observe\",\"id\":\""); put_raw(&tx, w->id, 36); put_lit(&tx, "\",\"source\":{\"function_id\":"); put_str(&tx, (Str){w->source, (int64_t)strlen(w->source)}); put_space(&tx, (Str){w->source, (int64_t)strlen(w->source)}, S(""));
  put_lit(&tx, ",\"capture\":[\"output\"]},\"target\":{\"function_id\":"); put_str(&tx, (Str){w->fid, (int64_t)strlen(w->fid)}); put_space(&tx, (Str){w->fid, (int64_t)strlen(w->fid)}, S("")); put_lit(&tx, "}}"); frame_end(at, 1);
}
static void watch_end(Ctx *c, void *env, int64_t i) {
  Watch *w = env; (void)i; w->over = true;
  if (w->conn->up) {
    size_t at = frame_begin(); put_lit(&tx, "{\"type\":\"unobserve\",\"id\":\""); put_raw(&tx, w->id, 36); put_lit(&tx, "\"}"); frame_end(at, 1);
    at = frame_begin(); put_lit(&tx, "{\"type\":\"unregisterfunction\",\"id\":"); put_str(&tx, (Str){w->fid, (int64_t)strlen(w->fid)}); put_c(&tx, '}'); frame_end(at, 1);
  }
  while (w->running) { w->waiter = c->fiber; park(); }
  Watch **p = &watches; while (*p != w) p = &(*p)->next;
  *p = w->next; free(w);
}
void watch_start(Ctx *c, const char *source, void (*f)(Ctx *, void *, int64_t), bool (*load)(In *, void *), void *env, size_t size, void (*save)(Buf *, void *)) {
  static uint64_t nth; Watch *w = calloc(1, sizeof *w); Ctx *up = alloc(c, sizeof *up); up->inv = c->inv;
  *w = (Watch){.next = watches, .conn = on, .up = up, .waiter = c->fiber, .source = source, .f = f, .load = load, .env = env, .size = size, .save = save};
  uuid_write(w->id, rnd(), rnd()); w->id[36] = 0; snprintf(w->fid, sizeof w->fid, "%.40s::observer-%.8s-%llu", on->part->name, w->id, (unsigned long long)++nth); watches = w;
  clean_later(c, watch_end, w); watch_say(w);
  while (!w->on && !w->why.n) { w->waiter = c->fiber; park(); }
  w->waiter = NULL;
  if (!w->on) iii_fail(c, S("cannot_observe"), w->why);
}
static void watch_answer(Str id, Str error) {
  for (Watch *w = watches; w; w = w->next) if (id.n == 38 && !memcmp(w->id, id.p + 1, 36)) {
    if (w->over) return;
    if (error.n) w->why = copy_to(room_of(w->up->inv, &w->up->inv->rg), error); else w->on = true;
    if (w->waiter) { wake(w->waiter); w->waiter = NULL; }
  }
}
static void put_failure(Buf *b, Str code, Str msg);
// Observers of functions that are known only while the program runs, each with an id that the program chose. They stay until
// they are taken away, and a new connection hears of them again.
typedef struct Ob { struct Ob *next; Conn *conn; Str id, text; const Function *news; Fiber *waiter; int due; bool said, over; enum { OB_PENDING, OB_ACTIVE, OB_FAILED, OB_ENDED } is; Str code, msg; } Ob; // `due`: answers that are still to come
static Ob *obs;
static Invocation *own_run(const Function *f, Str data);
static Str ob_text(Str s) { char *p = malloc((size_t)s.n + 1); memcpy(p, s.p, (size_t)s.n); return (Str){p, s.n}; }
static bool ob_live(Ob *o) { return o->conn->up || test_run; }
static void ob_say(Ob *o) { if (o->over) return; o->said = true; o->due++; size_t at = frame_begin(); put_raw(&tx, o->text.p, (size_t)o->text.n); frame_end(at, 1); }
static void ob_wake(Ob *o) { if (o->waiter) { wake(o->waiter); o->waiter = NULL; } }
static void ob_free(Ob *o) { for (Ob **p = &obs; *p; p = &(*p)->next) if (*p == o) { *p = o->next; break; } free((char *)o->id.p); free((char *)o->text.p); free((char *)o->code.p); free((char *)o->msg.p); free(o); }
static Ob *ob_find(Str id) { for (Ob *o = obs; o; o = o->next) if (str_eq(o->id, id)) return o; return NULL; }
static void ob_is(Ob *o, int is, Str code, Str msg) { free((char *)o->code.p); free((char *)o->msg.p); o->is = is; o->code = ob_text(code); o->msg = ob_text(msg); }
static void ob_put(Buf *b, Ob *o) {
  static const char *const names[] = {"Pending", "Observing", "Failed", "Over"}; put_lit(b, "{\"state\":\""); put_raw(b, names[o->is], strlen(names[o->is])); put_c(b, '"');
  if (o->is >= OB_FAILED) { put_lit(b, ",\"code\":"); put_str(b, o->code); put_lit(b, ",\"message\":"); put_str(b, o->msg); }
  put_c(b, '}');
}
static void ob_bye(Ob *o) { if (o->said && ob_live(o) && (o->due || o->is < OB_FAILED)) { size_t at = frame_begin(); put_lit(&tx, "{\"type\":\"unobserve\",\"id\":"); put_str(&tx, o->id); put_c(&tx, '}'); frame_end(at, 1); } }
bool observe_end(Ctx *c, Str id, int l) {
  (void)c; (void)l; Ob *o = ob_find(id); if (!o || o->over) return false;
  ob_bye(o); o->over = true; ob_wake(o); if (!o->due) ob_free(o); // else its answer is still on its way
  return true;
}
void observe_start(Ctx *c, Str id, Str source, Str to, Str to_space, Str args, Str when, Str space, Buf capture, Str metadata, int64_t times, int64_t expires, const Function *news) {
  if (!id.n || !source.n) { free(capture.p); iii_fail(c, S("invalid_input"), S("an observer needs an id and the function that it observes")); }
  if (times < 0 || expires < 0) { free(capture.p); iii_fail(c, S("invalid_input"), S("`times` and `expires_in` of an observer are more than 0")); }
  Ob *o = ob_find(id); if (o) { if (!o->over) ob_bye(o); free((char *)o->text.p); ob_is(o, OB_PENDING, S(""), S("")); } else { o = calloc(1, sizeof *o); o->id = ob_text(id); o->next = obs; obs = o; }
  Buf b = {0}; put_lit(&b, "{\"type\":\"observe\",\"id\":"); put_str(&b, id); put_lit(&b, ",\"source\":{\"function_id\":"); put_str(&b, source);
  put_space(&b, source, space);
  if (args.n && !str_eq(args, S("null"))) { put_lit(&b, ",\"args\":"); put_raw(&b, args.p, (size_t)args.n); }
  if (when.n && !str_eq(when, S("null"))) { put_lit(&b, ",\"filters\":"); put_raw(&b, when.p, (size_t)when.n); }
  if (capture.n) { put_lit(&b, ",\"capture\":"); put_raw(&b, capture.p, capture.n); } free(capture.p);
  put_lit(&b, "},\"target\":{\"function_id\":"); put_str(&b, to); put_space(&b, to, to_space); put_c(&b, '}');
  if (metadata.n && !str_eq(metadata, S("null"))) { put_lit(&b, ",\"metadata\":"); put_raw(&b, metadata.p, (size_t)metadata.n); }
  if (times) { put_lit(&b, ",\"max_fires\":"); put_int(&b, times); }
  if (expires) { put_lit(&b, ",\"expires_in_ms\":"); put_int(&b, expires); }
  if (test_run) put_lit(&b, ",\"told\":true");
  put_c(&b, '}');
  o->text = (Str){b.p, (int64_t)b.n}; o->conn = on; o->news = news; o->said = o->over = false;
  if (ob_live(o)) ob_say(o);
}
static void obs_down(Conn *k) { for (Ob *o = obs, *n; o; o = n) { n = o->next; if (o->conn != k) continue; o->due = 0; o->said = false; ob_wake(o); if (o->over) ob_free(o); } }
static bool ob_told(Str m, bool answer, Str why) { // gives whether it is one of these
  static Region rg; Str raw_id = part_of(m, "id"), id, code = {0}, msg = {0}; In in = {raw_id.p, raw_id.p + raw_id.n, &rg, NULL, 0}; if (!raw_id.n || !get_str(&in, &id)) return false;
  Ob *o = ob_find(id); if (!o) return false;
  if (answer && o->due) o->due--;
  if (o->due || o->over) { if (o->over && !o->due) ob_free(o); return true; } // of the one before, or nobody asks any more
  Str s = inside(part_of(m, "state")); if (!answer) why = part_of(m, "reason");
  int is = answer && why.n && !str_eq(why, S("null")) ? OB_FAILED : str_eq(s, S("active")) ? OB_ACTIVE : str_eq(s, S("error")) ? OB_FAILED : str_eq(s, S("disposed")) ? OB_ENDED : OB_PENDING;
  Str t = part_of(why, "code"); in = (In){t.p, t.p + t.n, &rg, NULL, 0}; if (!t.n || !get_str(&in, &code)) code = S("");
  t = part_of(why, "message"); in = (In){t.p, t.p + t.n, &rg, NULL, 0}; if (!t.n || !get_str(&in, &msg)) msg = S("");
  bool new = is != (int)o->is; if (new || is == OB_FAILED) ob_is(o, is, code, msg);
  if (new && is >= OB_FAILED && !o->news) fprintf(stderr, "the observer %.*s is over: %.*s: %.*s\n", (int)o->id.n, o->id.p, (int)o->code.n, o->code.p, (int)o->msg.n, o->msg.p);
  if (new && o->news) { static Buf b; b.n = 0; put_lit(&b, "{\"id\":"); put_str(&b, o->id); put_lit(&b, ",\"state\":"); ob_put(&b, o); put_c(&b, '}'); own_run(o->news, (Str){b.p, (int64_t)b.n}); }
  ob_wake(o); region_drop(&rg); return true;
}
bool observe_state(Ctx *c, Str id, Str *out, int l) {
  (void)l; Ob *o;
  while ((o = ob_find(id)) && !o->over && o->due) { Fiber *other = o->waiter; o->waiter = c->fiber; park(); if (other) wake(other); }
  if (!o || o->over) return false;
  static Buf b; b.n = 0; ob_put(&b, o); *out = copy_to(c->rg, (Str){b.p, (int64_t)b.n}); return true;
}
static void stand_in(Ctx *c, Heard *h, void *env, bool failed) { // for the function that this one stands in for
  size_t at = frame_begin(); put_lit(&tx, "{\"type\":\"invocationresult\",\"invocation_id\":\""); put_raw(&tx, h->id, 36); put_lit(&tx, "\",\"function_id\":"); put_str(&tx, (Str){h->w->fid, (int64_t)strlen(h->w->fid)});
  if (failed) put_failure(&tx, c->fail_code, c->fail_msg); else if (c->err) on->part->write_error(c, &tx); else { put_lit(&tx, ",\"result\":"); h->w->save(&tx, env); }
  put_c(&tx, '}'); frame_end(at, 1);
}
static void heard_body(Fiber *f) {
  Heard *h = f->arg; Watch *volatile w = h->w; void *land[LAND]; Ctx *c = &f->ctx;
  *c = (Ctx){.rg = &h->rg, .inv = w->up->inv, .fiber = f, .catch = land}; cur = c;
  if (MARK(land)) { step_keep(c, &h->rg); if (w->save) stand_in(c, h, NULL, true); else observer_end(c, true); }
  else {
    void *env = alloc(c, w->size); memcpy(env, w->env, w->size);
    In in = {h->data.p, h->data.p + h->data.n, c->rg, NULL, 0}; Str k; bool have = w->save && w->load(&in, env);
    if (!w->save && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("output"))) { have = w->load(&in, env); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
    if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
    w->f(c, env, 0); if (w->save) stand_in(c, h, env, false); else observer_end(c, false);
  }
  if (c->clean) clean_to(c, NULL);
  tasks_of(c, NULL);
  for (Task **t = &c->inv->tasks; *t;) if ((*t)->by == f) *t = (*t)->next; else t = &(*t)->next;
  region_drop(&h->rg); free(h);
  if (!--w->running && w->waiter && w->over) { wake(w->waiter); w->waiter = NULL; }
}
static bool watch_called(Str id, Str fid, Str data) {
  for (Watch *w = watches; w; w = w->next) if ((int64_t)strlen(w->fid) == fid.n && !memcmp(w->fid, fid.p, (size_t)fid.n)) {
    if (id.n == 36 && !w->save) { size_t at = frame_begin(); put_lit(&tx, "{\"type\":\"invocationresult\",\"invocation_id\":\""); put_raw(&tx, id.p, 36); put_lit(&tx, "\",\"function_id\":"); put_str(&tx, fid); put_lit(&tx, ",\"result\":null}"); frame_end(at, 1); }
    if (w->over) return true;
    Heard *h = calloc(1, sizeof *h); h->w = w; if (id.n == 36) memcpy(h->id, id.p, 36); h->data = copy_to(&h->rg, data); w->running++; wake(fiber_of(w->up->inv, heard_body, h)); return true;
  }
  return false;
}
typedef struct { Fiber *f; int64_t until; } Nap;
static Nap *naps; static int naps_n, naps_cap;
static void wait_out(Ctx *c, int64_t ms) {
  if (ms == INT64_MIN) { if (!test_run || sock < 0) return; ms = -1; } else if (ms < 0) ms = 0;
  if (test_run && sock >= 0) { Pending p; size_t at = call_begin(c, S("engine::test::sleep"), &p); put_int(&tx, ms); call_end(at); slots[p.slot].until = INT64_MAX; c->fiber->slot = p.slot; c->fiber->gen = slots[p.slot].gen; call_wait(c, p); return; }
  if (naps_n == naps_cap) naps = realloc(naps, sizeof(Nap) * (size_t)(naps_cap = naps_cap ? naps_cap * 2 : 16));
  naps[naps_n++] = (Nap){c->fiber, now_ms() + ms}; park();
}
// A function that yields does not wait on when its reader has left: it fails as it would at its next `yield`. Its clean-ups can wait.
static Stream *read_by(Ctx *c);
static void reader_back(Ctx *c, Stream *s), reader_left(Ctx *c, Stream *s);
void nap(Ctx *c, int64_t ms) { Stream *s = read_by(c); c->fiber->slot = -1; wait_out(c, ms); reader_left(c, s); }
// Other calls go on while a file is written, so in a test too: what they do meanwhile is one of the orders it tries.
static void test_others(Ctx *c) { if (sock < 0) return; Pending p; size_t at = call_begin(c, S("engine::test::sleep"), &p); put_lit(&tx, "\"write\""); call_end(at); slots[p.slot].until = INT64_MAX; call_wait(c, p); }
// Wakes who slept long enough, and gives how long the next one has.
static int naps_wake(int most) {
  if (!naps_n) return most;
  int64_t now = now_ms(), first = now + most;
  for (int i = 0; i < naps_n;) { if (naps[i].until <= now) { wake(naps[i].f); naps[i] = naps[--naps_n]; } else { if (naps[i].until < first) first = naps[i].until; i++; } }
  return ready ? 0 : (int)(first - now);
}
// Boxes: what one call leaves there, another one takes, in the order in which it came. Who waits has a nap that ends early.
typedef struct Letter { struct Letter *next; size_t n; char p[]; } Letter;
typedef struct Taker { struct Taker *next; Fiber *f; Letter *got; int32_t slot; uint32_t gen; } Taker;
typedef struct Mail { struct Mail *next; Str name; Letter *first, **last; int64_t held; Taker *takers; bool own; struct Mail *also; } Mail; // `own`: of one call, and gone with it
static Mail *boxes[256]; static uint64_t hash(Str s);
static Mail **box_at(Str name) { Mail **m = &boxes[hash(name) & 255]; while (*m && !str_eq((*m)->name, name)) m = &(*m)->next; return m; }
static Mail *box_of(Str name) {
  Mail **at = box_at(name); if (*at) return *at;
  Mail *m = calloc(1, sizeof *m + (size_t)name.n); char *p = (char *)(m + 1); memcpy(p, name.p, (size_t)name.n); m->name = (Str){p, name.n}; m->last = &m->first; return *at = m;
}
static void box_done(Mail *m) { if (m->first || m->takers || m->own) return; Mail **at = box_at(m->name); *at = m->next; free(m); }
static void box_empty(Mail *m) { for (Letter *x; (x = m->first);) { m->first = x->next; free(x); } m->last = &m->first; m->held = 0; }
Str box_own(Ctx *c, int l) {
  (void)l; char t[37] = "\1"; uuid_write(t + 1, rnd(), rnd()); Str name = copy_to(c->rg, (Str){t, 37});
  if (c->inv) { Mail *m = box_of(name); m->own = true; m->also = c->inv->boxes; c->inv->boxes = m; }
  return name;
}
int64_t box_close(Ctx *c, Str name, int l) {
  (void)c; (void)l; Mail *m = *box_at(name); if (!m) return 0;
  for (Invocation *v = m->own ? oldest : NULL; v; v = v->next) for (Mail **at = &v->boxes; *at; at = &(*at)->also) if (*at == m) { *at = m->also; m->own = false; goto out; }
out:; int64_t n = m->held; box_empty(m); box_done(m); return n;
}
static void boxes_end(Invocation *v) { for (Mail *m; (m = v->boxes);) { v->boxes = m->also; m->own = false; box_empty(m); box_done(m); } }
int64_t box_put(Ctx *c, Str name, Str text, int l) {
  (void)c; (void)l; if (name.n && *name.p == 1 && !*box_at(name)) return -1;
  Mail *m = box_of(name); Letter *x = malloc(sizeof *x + (size_t)text.n); x->next = NULL; x->n = (size_t)text.n; memcpy(x->p, text.p, x->n);
  Taker *t = m->takers;
  if (t) { // the one that waits the longest
    m->takers = t->next; t->got = x;
    if (t->slot >= 0) { Slot *q = &slots[t->slot]; if (q->used && !q->done && q->gen == t->gen) settle(q, (Reply){.ok = true, .value = S("null")}); }
    else { for (int i = 0; i < naps_n; i++) if (naps[i].f == t->f) { naps[i] = naps[--naps_n]; break; } wake(t->f); }
    box_done(m); return 0;
  }
  *m->last = x; m->last = &x->next; return ++m->held;
}
bool box_take(Ctx *c, Str name, int64_t within, Str *out, int l) {
  (void)l; Mail *m = box_of(name); Letter *x = m->first;
  if (x) { if (!(m->first = x->next)) m->last = &m->first; m->held--; box_done(m); }
  else if (within <= 0) { box_done(m); return false; }
  else {
    Stream *s = read_by(c); c->fiber->slot = -1;
    Taker t = {.f = c->fiber, .slot = -1}, **at = &m->takers; while (*at) at = &(*at)->next; *at = &t;
    if (test_run && sock >= 0) { Pending p; size_t a = call_begin(c, S("engine::test::sleep"), &p); put_int(&tx, within); call_end(a); slots[p.slot].until = INT64_MAX; c->fiber->slot = t.slot = p.slot; c->fiber->gen = t.gen = slots[p.slot].gen; call_wait(c, p); }
    else wait_out(c, within);
    x = t.got;
    if (x) reader_back(c, s);
    else { m = box_of(name); for (at = &m->takers; *at && *at != &t; at = &(*at)->next) {} if (*at) *at = t.next; box_done(m); reader_left(c, s); return false; }
  }
  char *p = region_alloc(c->rg, x->n + 1); memcpy(p, x->p, x->n); *out = (Str){p, (int64_t)x->n}; free(x); return true;
}
int64_t box_clear(Ctx *c, Str name, int l) { (void)c; (void)l; Mail **at = box_at(name), *m = *at; if (!m) return 0; int64_t n = m->held; box_empty(m); box_done(m); return n; }
// Turns: what has one name is done by one at a time, in the order in which they came.
static uint64_t hash(Str s);
typedef struct InTurn { struct InTurn *next; Fiber *f; int64_t got; } InTurn;
typedef struct Turn { struct Turn *next; Conn *conn; uint64_t h; int64_t id; InTurn *first, **last; int64_t n; char name[]; } Turn;
static Turn *turns[256]; static int64_t turn_ids; // a new id for each who gets it, so that giving it back twice does nothing
int64_t turn_take(Ctx *c, Str name, bool wait, int l) {
  (void)l; uint64_t h = hash(name); Turn **at = &turns[h & 255], *t = *at; Conn *k = c->inv->conn ? c->inv->conn : on;
  while (t && !(t->h == h && t->conn == k && t->n == name.n && !memcmp(t->name, name.p, (size_t)name.n))) t = t->next;
  if (!t) {
    t = malloc(sizeof *t + (size_t)name.n); *t = (Turn){.next = *at, .conn = k, .h = h, .id = (++turn_ids << 8) | (int64_t)(h & 255), .n = name.n}; memcpy(t->name, name.p, (size_t)name.n);
    t->last = &t->first; *at = t; return t->id;
  }
  if (!wait) return 0;
  InTurn w = {NULL, c->fiber, 0}; *t->last = &w; t->last = &w.next;
  while (!w.got) park();
  return w.got;
}
bool turn_give(Ctx *c, int64_t id, int l) {
  (void)c; (void)l;
  for (Turn **at = &turns[id & 255], *t; (t = *at); at = &t->next) if (t->id == id) {
    InTurn *w = t->first;
    if (!w) { *at = t->next; free(t); return true; }
    if (!(t->first = w->next)) t->last = &t->first;
    w->got = t->id = (++turn_ids << 8) | (id & 255); wake(w->f); return true;
  }
  return false;
}
bool worker_end(Ctx *c, int l) { (void)c; (void)l; if (!test_run) kill(getpid(), SIGTERM); return true; }
int64_t up_ms(Ctx *c, int l) { (void)c; (void)l; return tick_ms(); }
bool mesh_up(Ctx *c, int l) { (void)l; return test_run || (c->inv->conn && c->inv->conn->up); }
static const char cut_off[] = "stream_closed";
// For `f() ?> { Err(e) => .. }` around a function in which a call can fail: that failure is an `Err` here as well. What the worker
// itself did wrong, and a limit that is over, goes on.
bool attempt(Ctx *c, void (*f)(Ctx *, void *, int64_t), void *env, Reply *r) {
  Region *volatile rg = c->rg; void *land[LAND], **volatile was = c->catch; Clean *volatile clean = c->clean;
  if (!MARK(land)) { c->catch = land; f(c, env, 0); c->catch = was; return true; }
  step_keep(c, rg); c->catch = was; if (c->clean != clean) clean_to(c, clean);
  if (!c->of_call) iii_fail(c, c->fail_code, c->fail_msg);
  *r = (Reply){.code = c->fail_code, .msg = c->fail_msg}; return false;
}
void again_until(Ctx *c, int64_t times, void (*f)(Ctx *, void *, int64_t), void *env) {
  Region *volatile rg = c->rg;
  for (volatile int64_t k = 1;; k++) {
    void *land[LAND], **volatile was = c->catch; Clean *volatile clean = c->clean;
    if (!MARK(land)) { c->catch = land; f(c, env, 0); c->catch = was; return; }
    step_keep(c, rg); c->catch = was; if (c->clean != clean) clean_to(c, clean);
    static const char *const no[] = {"trap", "too_long", "recursion", "out_of_memory", "invalid_input", "function_not_found", "forbidden", "expect"}; // these come back
    bool same = k >= times || c->fail_code.p == cut_off; for (size_t i = 0; i < sizeof no / sizeof *no; i++) same |= str_eq(c->fail_code, (Str){no[i], (int64_t)strlen(no[i])});
    if (same) iii_fail(c, c->fail_code, c->fail_msg);
    nap(c, 100ll << (k < 8 ? k - 1 : 7));
  }
}

// ───────────────────────── connections of the program's own
// A fiber that waits for a socket is in a list, and the loop looks at all of them at once. A connection is a number: the
// place in the table and how often that place was used, so one that is closed is never taken for the next one.
typedef struct Wait { struct Wait *next; Fiber *f; int fd; short ev; int64_t until; bool late, gone; } Wait;
typedef struct { int fd; uint32_t nth; void *tls; Buf in; size_t at; bool over; int to; } Wire;
static Wait *waits; static size_t waits_n; static bool waits_woke; static Wire *wires; static int64_t wires_n;
static int net_no; static char net_text[200];
enum { NET_AWAY = 1, NET_CUT, NET_LATE };
int64_t net_why(Ctx *c, int l) { (void)c; (void)l; return net_no; }
Str net_says(Ctx *c, int l) { (void)l; return copy_to(c->rg, (Str){net_text, (int64_t)strlen(net_text)}); }
static bool net_bad(int no, const char *why) { net_no = no; snprintf(net_text, sizeof net_text, "%s", why); return false; }
static int64_t real_ms(void);
static int64_t net_until(int64_t ms) { return ms < 0 || ms > INT64_MAX / 2 ? INT64_MAX : real_ms() + ms; }
static bool net_wait(Ctx *c, int fd, short ev, int64_t until) {
  Wait w = {waits, c->fiber, fd, ev, until, false, false}; waits = &w; waits_n++; park();
  if (w.gone) return net_bad(NET_CUT, "it was closed here");
  return w.late ? net_bad(NET_LATE, "it took too long") : true;
}
static void waits_look(const struct pollfd *w) { // in the order of the list, as `waits_poll` wrote them
  int64_t now = 0;
  for (Wait **at = &waits, *k; (k = *at); w++) {
    if (!w->revents && !k->gone) { if (k->until == INT64_MAX) { at = &k->next; continue; } if (!now) now = real_ms(); if (now < k->until) { at = &k->next; continue; } k->late = true; }
    *at = k->next; waits_n--; waits_woke = true; wake(k->f);
  }
}
static int waits_poll(struct pollfd *w, int left) {
  int64_t now = real_ms();
  for (Wait *k = waits; k; k = k->next) { *w++ = (struct pollfd){k->gone ? -1 : k->fd, k->ev, 0}; int64_t t = k->gone ? 0 : k->until - now; if (t < left) left = t < 0 ? 0 : (int)t; }
  return left;
}
static Wire *wire(int64_t id) { int64_t i = id & 0xffffff; Wire *w = i < wires_n ? &wires[i] : NULL; if (w && w->fd >= 0 && w->nth == (uint32_t)(id >> 24)) return w; net_bad(NET_CUT, "it is closed"); return NULL; }
static int64_t wire_new(int fd) {
  int64_t i = 0; while (i < wires_n && wires[i].fd >= 0) i++;
  if (i == wires_n) { int64_t n = wires_n ? wires_n * 2 : 16; wires = realloc(wires, (size_t)n * sizeof *wires); for (int64_t k = wires_n; k < n; k++) wires[k] = (Wire){.fd = -1}; wires_n = n; }
  wires[i] = (Wire){.fd = fd, .nth = (wires[i].nth + 1) & 0xffffffff}; return (int64_t)wires[i].nth << 24 | i;
}
static void fd_ready(int fd, bool tcp) { fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK); fcntl(fd, F_SETFD, FD_CLOEXEC); int one = 1; if (tcp) { setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one); setsockopt(fd, SOL_SOCKET, SO_KEEPALIVE, &one, sizeof one); } }
bool net_close(Ctx *c, int64_t id, int l) {
  (void)c; (void)l; Wire *w = wire(id); if (!w) return false;
  for (Wait *k = waits; k; k = k->next) if (k->fd == w->fd) k->gone = true;
  if (w->tls) { ssl.err_clear(); ssl.shutdown(w->tls); ssl.free_(w->tls); }
  if (w->to) close(w->to); close(w->fd); free(w->in.p); *w = (Wire){.fd = -1, .nth = w->nth}; return true;
}
// Names are looked up on a thread of their own, since the system only offers to wait for the answer.
typedef struct { char host[256], port[8]; int tell[2], held, no; struct addrinfo *all; } Look;
static void look_drop(Look *k) { if (__atomic_sub_fetch(&k->held, 1, __ATOMIC_ACQ_REL)) return; if (k->all) freeaddrinfo(k->all); close(k->tell[0]); close(k->tell[1]); free(k); }
static void *look_up(void *p) { Look *k = p; struct addrinfo want = {.ai_socktype = SOCK_STREAM}; k->no = getaddrinfo(k->host, k->port, &want, &k->all); char one = 1; while (write(k->tell[1], &one, 1) < 0 && errno == EINTR) {} look_drop(k); return NULL; }
static Look *look(Ctx *c, Str host, int64_t port, int64_t until) {
  if (!host.n || host.n >= 256 || memchr(host.p, 0, (size_t)host.n)) { net_bad(NET_AWAY, "this is no name of a machine"); return NULL; }
  if (port < 0 || port > 65535) { net_bad(NET_AWAY, "a port is from 1 to 65535"); return NULL; }
  Look *k = calloc(1, sizeof *k); k->held = 1; memcpy(k->host, host.p, (size_t)host.n); snprintf(k->port, sizeof k->port, "%d", (int)port);
  if (pipe(k->tell)) { free(k); net_bad(NET_AWAY, strerror(errno)); return NULL; }
  fcntl(k->tell[0], F_SETFD, FD_CLOEXEC); fcntl(k->tell[1], F_SETFD, FD_CLOEXEC);
  struct addrinfo want = {.ai_socktype = SOCK_STREAM, .ai_flags = AI_NUMERICHOST}; k->no = getaddrinfo(k->host, k->port, &want, &k->all);
  if (k->no) {
    sigset_t all, was; sigfillset(&all); pthread_sigmask(SIG_SETMASK, &all, &was); pthread_t t; k->held = 2; int no = pthread_create(&t, NULL, look_up, k); pthread_sigmask(SIG_SETMASK, &was, NULL);
    if (no) { k->held = 1; look_drop(k); net_bad(NET_AWAY, strerror(no)); return NULL; }
    pthread_detach(t); if (!net_wait(c, k->tell[0], POLLIN, until)) { look_drop(k); return NULL; }
  }
  if (k->no) { net_bad(NET_AWAY, gai_strerror(k->no)); look_drop(k); return NULL; }
  return k;
}
static int net_join(Ctx *c, const struct sockaddr *a, socklen_t n, int64_t until) {
  int fd = socket(a->sa_family, SOCK_STREAM, 0); if (fd < 0) { net_bad(NET_AWAY, strerror(errno)); return -1; }
  fd_ready(fd, a->sa_family != AF_UNIX);
  if (!connect(fd, a, n)) return fd;
  int no = errno; socklen_t m = sizeof no;
  if (no == EINPROGRESS) { if (!net_wait(c, fd, POLLOUT, until)) { close(fd); return -1; } no = errno; if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &no, &m)) no = errno; if (!no) return fd; }
  close(fd); net_bad(NET_AWAY, strerror(no)); return -1;
}
// A host that starts with `/` is a socket of this machine, by its path.
static bool net_path(Str host, struct sockaddr_un *u) { *u = (struct sockaddr_un){.sun_family = AF_UNIX}; if ((size_t)host.n >= sizeof u->sun_path || memchr(host.p, 0, (size_t)host.n)) return net_bad(NET_AWAY, "the path is too long for a socket"); memcpy(u->sun_path, host.p, (size_t)host.n); return true; }
// `example.com:443`, `[::1]:80`, `/run/it.sock` or `redis://user:word@example.com:6379/0`. A port of -1 is none that it says.
typedef struct { Str host; int64_t port; } Address;
static Str trim(Str s) { while (s.n && (*s.p == ' ' || *s.p == '\t')) { s.p++; s.n--; } while (s.n && (s.p[s.n - 1] == ' ' || s.p[s.n - 1] == '\t')) s.n--; return s; }
static Address address_of(Str s) {
  s = trim(s); Address a = {s, -1}; const char *q = s.n ? memmem(s.p, (size_t)s.n, "://", 3) : NULL;
  if (q) {
    Str w = {s.p, q - s.p}; static const struct { const char *name; int port; } known[] = {{"http", 80}, {"ws", 80}, {"https", 443}, {"wss", 443}, {"redis", 6379}, {"rediss", 6379}, {"postgres", 5432}, {"postgresql", 5432}, {"mysql", 3306}, {"amqp", 5672}, {"amqps", 5671}};
    for (size_t i = 0; i < sizeof known / sizeof *known; i++) if ((int64_t)strlen(known[i].name) == w.n && !strncasecmp(known[i].name, w.p, (size_t)w.n)) a.port = known[i].port;
    s.n -= q + 3 - s.p; s.p = q + 3; if (s.n && *s.p != '/') { const char *e = memchr(s.p, '/', (size_t)s.n); if (e) s.n = e - s.p; for (int64_t i = s.n - 1; i >= 0; i--) if (s.p[i] == '@') { s.p += i + 1; s.n -= i + 1; break; } }
    a.host = s;
  }
  if (!s.n || *s.p == '/') return a;
  int64_t i = s.n - 1, port = 0, k = 1; for (; i >= 0 && s.p[i] >= '0' && s.p[i] <= '9' && s.n - i < 7; i--) { port += (s.p[i] - '0') * k; k *= 10; }
  bool six = *s.p == '['; if (i >= 0 && i < s.n - 1 && s.p[i] == ':' && (six ? i > 0 && s.p[i - 1] == ']' : !memchr(s.p, ':', (size_t)i))) { a.port = port; s.n = i; }
  if (six && s.n > 1 && s.p[s.n - 1] == ']') { s.p++; s.n -= 2; }
  a.host = s; return a;
}
static bool is_place(int kind, Str at) { for (int64_t i = 0; i < place_n; i++) if (places[i].said && places[i].kind == kind && places[i].n == (size_t)at.n && !memcmp(places[i].at, at.p, places[i].n)) return true; return false; }
static bool host_fits(Str of, Address a) {
  while (of.n) {
    const char *q = memchr(of.p, ',', (size_t)of.n); Str one = {of.p, q ? q - of.p : of.n}; of.p += one.n; of.n -= one.n; if (q) { of.p++; of.n--; }
    Address b = address_of(one); if (!b.host.n || (b.port >= 0 && b.port != a.port)) continue;
    if (*a.host.p == '/' || *b.host.p == '/') { if (str_eq(a.host, b.host)) return true; continue; }
    if (b.host.n == 1 && *b.host.p == '*') return true;
    if (b.host.n > 2 && b.host.p[0] == '*' && b.host.p[1] == '.') { int64_t m = b.host.n - 1; if (a.host.n > m && !strncasecmp(a.host.p + a.host.n - m, b.host.p + 1, (size_t)m)) return true; continue; }
    if (a.host.n == b.host.n && !strncasecmp(a.host.p, b.host.p, (size_t)a.host.n)) return true;
  }
  return false;
}
// In a test, a worker reaches only the ports that it opened itself: the one it asked for, and the one it got.
typedef struct { int64_t said, got; } Opened; static Opened *opened; static int opened_n;
static Str test_socket(Ctx *c, Str path) { char t[96]; uint64_t h = 1469598103934665603ull; for (int64_t i = 0; i < path.n; i++) h = (h ^ (unsigned char)path.p[i]) * 1099511628211ull; char *b = my_folder(); int k = snprintf(t, sizeof t, "%s/%08x.sock", b, (unsigned)h); free(b); return k > 0 && k < (int)sizeof t ? copy_to(c->rg, (Str){t, k}) : path; }
Str net_name(Ctx *c, int64_t id, bool other, int l);
#include "hold.h"
static bool stdio_open(int64_t *out);
static bool net_join_to(Ctx *c, Str host, int64_t port, int64_t ms, int64_t *out);
static bool net_bind_to(Ctx *c, Str host, int64_t port, int64_t *out);
bool net_open(Ctx *c, Str of, Str to, int64_t ms, int64_t *out, int l) {
  (void)l; *out = 0; Address a = address_of(to);
  if (!a.host.n) return net_bad(NET_AWAY, "nobody said where it is");
  if (!is_place(IN_HOST, of) || !host_fits(of, a)) return net_bad(NET_AWAY, "the resource does not name it, so this worker may not connect to it");
  if (*a.host.p != '/' && a.port < 0) return net_bad(NET_AWAY, "it says no port: write `example.com:443`");
  if (str_eq(a.host, S("/dev/stdio"))) return test_run ? net_bad(NET_AWAY, "a test has no input of its own") : stdio_open(out);
  if (hold_to && *a.host.p != '/') { char h[256]; if (a.host.n >= (int64_t)sizeof h) return net_bad(NET_AWAY, "nobody has such a long name"); memcpy(h, a.host.p, (size_t)a.host.n); h[a.host.n] = 0; if (!given_port("net", h, a.port)) return net_bad(NET_AWAY, "whoever added this worker did not allow it"); }
  if (test_run && !test_real) {
    if (*a.host.p == '/') a.host = test_socket(c, a.host);
    else { int i = 0; while (i < opened_n && opened[i].said != a.port && opened[i].got != a.port) i++; if (i == opened_n) return net_bad(NET_AWAY, "a test reaches only what it opened itself"); a = (Address){S("127.0.0.1"), opened[i].got}; }
  }
  return net_join_to(c, a.host, a.port, ms, out);
}
Str net_host(Ctx *c, Str to, int l) { (void)l; Address a = address_of(to); return copy_to(c->rg, a.host); }
bool net_listen(Ctx *c, Str at, int64_t *out, int l) {
  (void)l; *out = 0; if (!is_place(IN_PORT, at)) return net_bad(NET_AWAY, "no resource names this port");
  Str s = trim(at); Address a = address_of(s); bool digits = s.n > 0; for (int64_t i = 0; i < s.n; i++) digits &= s.p[i] >= '0' && s.p[i] <= '9';
  if (digits) { a = (Address){S("127.0.0.1"), 0}; for (int64_t i = 0; i < s.n && a.port < 65536; i++) a.port = a.port * 10 + (s.p[i] - '0'); }
  if (!a.host.n || (*a.host.p != '/' && (a.port < 0 || a.port > 65535))) return net_bad(NET_AWAY, "this is no port");
  if (!test_run || test_real) return net_bind_to(c, a.host, a.port, out);
  if (*a.host.p == '/') return net_bind_to(c, test_socket(c, a.host), 0, out);
  if (!net_bind_to(c, S("127.0.0.1"), 0, out)) return false;
  Str n = net_name(c, *out, false, 0); opened = realloc(opened, (size_t)(opened_n + 1) * sizeof *opened); if (!opened) abort(); opened[opened_n++] = (Opened){a.port, address_of(n).port}; return true;
}
static bool net_join_to(Ctx *c, Str host, int64_t port, int64_t ms, int64_t *out) {
  int64_t until = net_until(ms); int fd = -1;
  if (host.n && *host.p == '/') { struct sockaddr_un u; if (net_path(host, &u)) fd = net_join(c, (struct sockaddr *)&u, sizeof u, until); }
  else { Look *k = look(c, host, port, until); if (!k) return false; for (struct addrinfo *a = k->all; a && fd < 0; a = a->ai_next) { fd = net_join(c, a->ai_addr, a->ai_addrlen, until); if (fd < 0 && net_no == NET_LATE) break; } look_drop(k); }
  if (fd < 0) return false;
  *out = wire_new(fd); return true;
}
// TLS on a connection that is there, from now on. `names` are the protocols to offer, each after its length.
bool net_secure(Ctx *c, int64_t id, Str host, bool check, Str names, int64_t ms, int l) {
  (void)l; Wire *w = wire(id); if (!w) return false;
  const char *no = tls_load(); if (no) return net_bad(NET_AWAY, no);
  char name[256]; if (host.n >= 256) return net_bad(NET_AWAY, "the name is too long"); memcpy(name, host.p, (size_t)host.n); name[host.n] = 0;
  void *t = tls_for(w->fd, name, check); if (!t) return net_bad(NET_AWAY, "OpenSSL makes no connection");
  if (names.n && ssl.set_alpn) ssl.set_alpn(t, (const unsigned char *)names.p, (unsigned)names.n);
  w->tls = t;
  for (int64_t until = net_until(ms);;) {
    ssl.err_clear(); errno = 0; int k = ssl.connect(t); if (k == 1) return true;
    short ev = 0; ssize_t r = tls_said(t, k, &ev); int e = errno;
    if (r < 0 && e == EAGAIN) { if (!net_wait(c, w->fd, ev, until) || !(w = wire(id))) return false; continue; }
    char why[200]; tls_why(t, e, why, sizeof why); return net_bad(NET_AWAY, why);
  }
}
// This program's own input and output, for who started it: `unix("/dev/stdio")`. What it prints goes to its errors from then on.
static bool stdio_taken;
static bool stdio_open(int64_t *out) {
  if (stdio_taken) return net_bad(NET_AWAY, "the input and the output of this program are taken already");
  int in = dup(0), to = dup(1); if (in < 0 || to < 0) { net_bad(NET_AWAY, strerror(errno)); if (in >= 0) close(in); return false; }
  fcntl(in, F_SETFD, FD_CLOEXEC); fcntl(to, F_SETFD, FD_CLOEXEC); fflush(stdout); dup2(2, 1); signal(SIGPIPE, SIG_IGN); stdio_taken = true;
  int64_t id = wire_new(in); wire(id)->to = to; *out = id; return true;
}
// Others can have these files too, so they stay as they are: each is asked first, and then it does not hold anything up.
static ssize_t stdio_do(int fd, char *p, size_t n, short ev) {
  struct pollfd f = {.fd = fd, .events = ev}; int k = poll(&f, 1, 0); if (k <= 0) { if (!k) errno = EAGAIN; return -1; }
  return ev == POLLIN ? read(fd, p, n) : write(fd, p, n > 4096 ? 4096 : n);
}
static ssize_t wire_recv(Wire *w, char *p, size_t n, short *ev) {
  if (w->to) { *ev = POLLIN; moment++; return stdio_do(w->fd, p, n, POLLIN); }
  *ev = POLLIN; moment++; if (!w->tls) return recv(w->fd, p, n, 0);
  errno = 0; ssl.err_clear(); int k = ssl.read(w->tls, p, n > 1 << 30 ? 1 << 30 : (int)n); return k > 0 ? k : tls_said(w->tls, k, ev);
}
// What came: up to `most` bytes, as soon as there are any; or exactly as many; or all up to and with `end`.
bool net_read(Ctx *c, int64_t id, int64_t most, bool all, Str end, int64_t ms, Str *out, int l) {
  (void)l; *out = S(""); int64_t until = net_until(ms); size_t seen = 0; if (most < 0) most = 0;
  for (;;) {
    Wire *w = wire(id); if (!w) return false;
    size_t have = w->in.n - w->at, take = 0; const char *p = w->in.p + w->at;
    if (end.n) {
      if (have > seen) { size_t from = seen > (size_t)end.n ? seen - (size_t)end.n : 0; const char *e = memmem(p + from, have - from, end.p, (size_t)end.n); if (e) take = (size_t)(e - p) + (size_t)end.n; seen = have; }
      if (take > (size_t)most || (!take && have >= (size_t)most)) return net_bad(NET_CUT, "it is longer than it may be");
    } else if (all ? have >= (size_t)most : have > 0) take = have < (size_t)most ? have : (size_t)most;
    if (take || !most || (w->over && !all && !end.n)) {
      char *r = alloc(c, take); if (take) memcpy(r, p, take); w->at += take; if (w->at == w->in.n) { w->at = w->in.n = 0; if (w->in.cap > 1 << 20) { free(w->in.p); w->in = (Buf){0}; } }
      *out = (Str){r, (int64_t)take}; return true;
    }
    if (w->over) return net_bad(NET_CUT, "the other side closed it");
    if (w->at && w->at >= w->in.n / 2) { memmove(w->in.p, w->in.p + w->at, have); w->in.n = have; w->at = 0; }
    size_t want = all && (size_t)most > have && (size_t)most - have < 16 << 20 ? (size_t)most - have : 0; buf_need(&w->in, want > 16384 ? want : 16384);
    short ev; ssize_t g = wire_recv(w, w->in.p + w->in.n, w->in.cap - w->in.n, &ev);
    if (g > 0) { w->in.n += (size_t)g; continue; }
    if (g == 0) { w->over = true; continue; }
    if (errno == EINTR) continue;
    if (errno != EAGAIN) return net_bad(NET_CUT, strerror(errno));
    if (!net_wait(c, w->fd, ev, until)) return false;
  }
}
bool net_write(Ctx *c, int64_t id, Str b, int64_t ms, int l) {
  (void)l; int64_t until = net_until(ms);
  for (size_t at = 0; at < (size_t)b.n;) {
    Wire *w = wire(id); if (!w) return false;
    short ev = POLLOUT; ssize_t k; size_t n = (size_t)b.n - at;
    if (w->to) k = stdio_do(w->to, (char *)b.p + at, n, POLLOUT); else if (!w->tls) k = send(w->fd, b.p + at, n, MSG_NOSIGNAL);
    else { errno = 0; ssl.err_clear(); int g = ssl.write(w->tls, b.p + at, n > 1 << 30 ? 1 << 30 : (int)n); k = g > 0 ? g : tls_said(w->tls, g, &ev); if (!k) { k = -1; errno = EPIPE; } }
    if (k > 0) { at += (size_t)k; continue; }
    if (errno == EINTR) continue;
    if (errno != EAGAIN) return net_bad(NET_CUT, strerror(errno));
    if (!net_wait(c, w->to && ev == POLLOUT ? w->to : w->fd, ev, until)) return false;
  }
  return true;
}
// No more of this side; the other one can still send.
bool net_end(Ctx *c, int64_t id, int l) { (void)c; (void)l; Wire *w = wire(id); if (!w) return false; if (w->tls) { ssl.err_clear(); ssl.shutdown(w->tls); } if (w->to) { close(w->to); w->to = open("/dev/null", O_WRONLY | O_CLOEXEC); } else shutdown(w->fd, SHUT_WR); return true; }
static bool net_bind_to(Ctx *c, Str host, int64_t port, int64_t *out) {
  int fd = -1, one = 1;
  if (host.n && *host.p == '/') {
    struct sockaddr_un u; if (!net_path(host, &u)) return false;
    fd = socket(AF_UNIX, SOCK_STREAM, 0); if (fd < 0 || bind(fd, (struct sockaddr *)&u, sizeof u) || listen(fd, 1024)) { net_bad(NET_AWAY, strerror(errno)); if (fd >= 0) close(fd); return false; }
  } else {
    Look *k = look(c, host, port, INT64_MAX); if (!k) return false;
    for (struct addrinfo *a = k->all; a && fd < 0; a = a->ai_next) {
      fd = socket(a->ai_family, SOCK_STREAM, 0); if (fd < 0) { net_bad(NET_AWAY, strerror(errno)); continue; }
      setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
      if (bind(fd, a->ai_addr, a->ai_addrlen) || listen(fd, 1024)) { net_bad(NET_AWAY, strerror(errno)); close(fd); fd = -1; }
    }
    look_drop(k); if (fd < 0) return false;
  }
  fd_ready(fd, false); *out = wire_new(fd); return true;
}
bool net_accept(Ctx *c, int64_t id, int64_t ms, int64_t *out, int l) {
  (void)l; *out = 0; int64_t until = net_until(ms);
  for (;;) {
    Wire *w = wire(id); if (!w) return false;
    int fd = accept(w->fd, NULL, NULL); if (fd >= 0) { fd_ready(fd, true); *out = wire_new(fd); return true; }
    if (errno == EINTR || errno == ECONNABORTED) continue;
    if (errno != EAGAIN) return net_bad(NET_CUT, strerror(errno));
    if (!net_wait(c, w->fd, POLLIN, until)) return false;
  }
}
// The address of this side, or of the other one: `127.0.0.1:5432`.
Str net_name(Ctx *c, int64_t id, bool other, int l) {
  (void)l; Wire *w = wire(id); if (!w) return S("");
  struct sockaddr_storage a; socklen_t n = sizeof a; if ((other ? getpeername : getsockname)(w->fd, (struct sockaddr *)&a, &n) || a.ss_family == AF_UNIX) return S("");
  char h[64], p[8], t[80]; if (getnameinfo((struct sockaddr *)&a, n, h, sizeof h, p, sizeof p, NI_NUMERICHOST | NI_NUMERICSERV)) return S("");
  int k = snprintf(t, sizeof t, a.ss_family == AF_INET6 ? "[%s]:%s" : "%s:%s", h, p); return copy_to(c->rg, (Str){t, k});
}

// ───────────────────────── any value, for a test. All comes from a row of choices, so a failure can be made smaller and run again
static int64_t choice[4096]; static int choice_n, choice_at, choice_mark, choice_given = -1; static uint64_t choice_seed; static Buf drawn_;
static void draw_begin(void) {
  const char *g = getenv("III_TEST_DRAWS"), *k = getenv("III_TEST_CASE"); choice_seed = k ? strtoull(k, NULL, 10) * 0xd1342543de82ef95ull : 0;
  if (g) { choice_given = 0; for (char *e; *g && choice_given < 4096; g = *e ? e + 1 : e) choice[choice_given++] = strtoll(g, &e, 10); }
}
int64_t draw(Ctx *c, int64_t n) {
  (void)c; if (n < 2) return 0;
  if (choice_at < choice_n) return choice[choice_at++] % n; // once more
  if (choice_at >= 4096) return 0;
  int64_t v = 0;
  if (choice_given >= 0) v = choice_at < choice_given && choice[choice_at] > 0 ? choice[choice_at] % n : 0;
  else { uint64_t z = choice_seed += 0x9e3779b97f4a7c15ull; z = (z ^ z >> 30) * 0xbf58476d1ce4e5b9ull; z = (z ^ z >> 27) * 0x94d049bb133111ebull; v = (int64_t)((z ^ z >> 31) % (uint64_t)n); }
  choice[choice_at++] = v; choice_n = choice_at; return v;
}
void draw_mark(void) { choice_mark = choice_at; }
void draw_again(void) { choice_at = choice_mark; }
int64_t any_int(Ctx *c) { switch (draw(c, 8)) { case 5: return -draw(c, 10); case 6: return draw(c, 1000000); case 7: return -draw(c, 1000000); default: return draw(c, 10); } }
Str any_text(Ctx *c) {
  static const char *const some[] = {"a", "b", "", "A", " a", "\"\\", "\u00e9\n", "a/b", "../a", "null"};
  int64_t k = draw(c, 16); if (k < 6) k = 0; else if (k < 8) k = 1; else k -= 6; return (Str){some[k], (int64_t)strlen(some[k])};
}
Str any_text_of(Ctx *c, Str start, int64_t least, int64_t most) { // as `any_text`, for a type that says how it starts or how long it is
  Str t = any_text(c); int64_t n = start.n + t.n; if (n < least) n = least; if (n > most) n = most; if (n < 0) n = 0;
  char *p = alloc(c, (size_t)n + 1); for (int64_t i = 0; i < n; i++) p[i] = i < start.n ? start.p[i] : i < start.n + t.n ? t.p[i - start.n] : 'a';
  return (Str){p, n};
}
Buf *drawn(const char *name) { put_lit(&drawn_, "\n\1"); put_raw(&drawn_, name, strlen(name)); put_lit(&drawn_, " = "); return &drawn_; }
static void draws_show(void) { // after what went wrong
  if (!drawn_.n) return;
  fprintf(stderr, "%.*s\n\1\1", (int)drawn_.n, drawn_.p); for (int i = 0; i < choice_n; i++) fprintf(stderr, i ? ",%lld" : "%lld", (long long)choice[i]);
}

// ───────────────────────── resources: a value that is replaced stays until nobody can see it
static Entry *retired, **retired_end = &retired;
static void retire(Entry *e) { e->stamp = seq; e->next_retired = NULL; *retired_end = e; retired_end = &e->next_retired; }
static void sweep(void) {
  const Invocation *v = oldest; while (v && v->copies) v = v->next;
  uint64_t low = v ? v->seq : seq;
  while (retired && (retired->stamp <= low)) { Entry *e = retired; retired = e->next_retired; if (!retired) retired_end = &retired; free(e->value); free((void *)e->key.p); free(e); }
}
bool copies(const Ctx *c) { return c->inv && c->inv->copies; }
uint64_t hash_seed;
uint64_t hash_str(Str s);
static uint64_t hash(Str s) {
  uint64_t k = hash_seed;
  uint64_t h = k ^ (uint64_t)s.n; const char *p = s.p; int64_t n = s.n;
  for (; n >= 8; n -= 8, p += 8) { uint64_t v; memcpy(&v, p, 8); __uint128_t m = (__uint128_t)(h ^ v) * 0x9e3779b97f4a7c15ull; h = (uint64_t)m ^ (uint64_t)(m >> 64); }
  uint64_t v = 0; if (n) memcpy(&v, p, (size_t)n); __uint128_t m = (__uint128_t)(h ^ v ^ k) * 0xd6e8feb86659fd93ull;
  return (uint64_t)m ^ (uint64_t)(m >> 64);
}
uint64_t hash_str(Str s) { return hash(s); }
#define GONE ((Entry *)1)
static Entry **table_at(Table *t, Str key, uint64_t h) {
  if (!t->cap) return NULL;
  for (size_t i = h & (t->cap - 1);; i = (i + 1) & (t->cap - 1)) { Entry *e = t->slots[i]; if (!e) return NULL; if (e != GONE && e->hash == h && str_eq(e->key, key)) return &t->slots[i]; }
}
void *table_get(Table *t, Str key) { looked_in = true; Entry **s = table_at(t, key, hash(key)); return s ? (*s)->value : NULL; }
static void close_ranks(Table *t) { size_t k = 0; for (size_t i = 0; i < t->ordered; i++) if (t->order[i]) { t->order[k] = t->order[i]; t->order[k]->nth = k; k++; } t->ordered = k; }
static void table_free(Table *t) { free(t->slots); free(t->order); t->slots = t->order = NULL; t->cap = t->ordered = t->order_cap = 0; }
int64_t table_len(Table *t) { looked_in = true; return (int64_t)t->n; }
void table_set(Table *t, Str key, void *value) {
  looked_in = true; half = false;
  uint64_t h = hash(key);
  Entry *e = malloc(sizeof *e); char *k = malloc((size_t)key.n + 1); memcpy(k, key.p, (size_t)key.n);
  *e = (Entry){.hash = h, .key = {k, key.n}, .value = value};
  Entry **s = table_at(t, key, h);
  if (s) { e->nth = (*s)->nth; retire(*s); *s = t->order[e->nth] = e; return; }
  if ((t->used + 1) * 4 > t->cap * 3) {
    size_t cap = 64; while (cap < (t->n + 1) * 2) cap *= 2;
    Entry **old = t->slots; size_t was = t->cap;
    t->slots = calloc(cap, sizeof *t->slots); t->cap = cap; t->used = t->n;
    for (size_t i = 0; i < was; i++) if (old[i] && old[i] != GONE) { size_t j = old[i]->hash & (cap - 1); while (t->slots[j]) j = (j + 1) & (cap - 1); t->slots[j] = old[i]; }
    free(old);
  }
  size_t j = h & (t->cap - 1); while (t->slots[j]) j = (j + 1) & (t->cap - 1);
  if (t->ordered == t->order_cap) {
    if (t->n * 2 < t->ordered) close_ranks(t); else t->order = realloc(t->order, (t->order_cap = t->order_cap ? t->order_cap * 2 : 8) * sizeof *t->order);
  }
  e->nth = t->ordered; t->order[t->ordered++] = e;
  t->slots[j] = e; t->n++; t->used++;
}
bool table_delete(Table *t, Str key) { looked_in = true; Entry **s = table_at(t, key, hash(key)); if (!s) return false; t->order[(*s)->nth] = NULL; if (!--t->n) t->ordered = 0; retire(*s); *s = GONE; return true; }
// Of a table with a file, whose note comes next.
bool table_drop(Table *t, Str key) { half = true; bool g = table_delete(t, key); if (!g) half = false; return g; }
void table_clear(Table *t) { looked_in = true; for (size_t i = 0; i < t->cap; i++) { if (t->slots[i] && t->slots[i] != GONE) retire(t->slots[i]); t->slots[i] = NULL; } t->n = t->used = t->ordered = 0; }

// Tables in a table. A group is there as long as it has a key.
Table *group_at(Table *t, Str group, bool make) {
  looked_in = true;
  static Table none; Table *g = table_get(t, group); if (g || !make) return g ? g : &none;
  g = calloc(1, sizeof *g); table_set(t, group, g); return g;
}
void group_tidy(Table *t, Str group) { Table *g = table_get(t, group); if (g && !g->n) { table_free(g); table_delete(t, group); } }
void groups_clear(Table *t) { for (size_t i = 0; i < t->cap; i++) if (t->slots[i] && t->slots[i] != GONE) { Table *g = t->slots[i]->value; table_clear(g); table_free(g); } table_clear(t); }
Str group_key(Ctx *c, Str g, Str key) { char *p = alloc(c, (size_t)(g.n + key.n + 1)); memcpy(p, g.p, (size_t)g.n); p[g.n] = 0; memcpy(p + g.n + 1, key.p, (size_t)key.n); return (Str){p, g.n + key.n + 1}; }

// A table that stays: each change is a line at the end of a file, `{"k":..,"v":..}`, or without `v` where a key goes.
static Table *logs;
static void logs_write(void) {
  static int sync = -1; if (sync < 0) { const char *s = getenv("III_FSYNC"); sync = s && *s == '1'; }
  for (Table *t = logs; t; t = t->next_log) {
    for (size_t i = 0; i < t->log.n;) { ssize_t k = write(t->fd, t->log.p + i, t->log.n - i); if (k < 0) { if (errno == EINTR) continue; fprintf(stderr, "%s: %s\n", t->path, strerror(errno)); _exit(1); } i += (size_t)k; }
    if (t->log.n && sync) fdatasync(t->fd);
    t->log.n = 0;
  }
}
void table_note(Table *t, Str key, const Buf *value) {
  half = value != NULL;
  put_lit(&t->log, "{\"k\":"); put_str(&t->log, key);
  if (value) { put_lit(&t->log, ",\"v\":"); put_raw(&t->log, value->p, value->n); }
  put_lit(&t->log, "}\n");
}
static _Noreturn void bad_log(const char *path, const char *why) { fprintf(stderr, "%s: %s\n", path, why); exit(1); }
void table_open(Ctx *c, Table *t, Str at, bool (*set)(Ctx *c, Str key, Str text)) {
  char *path = malloc((size_t)at.n + 1); memcpy(path, at.p, (size_t)at.n); path[at.n] = 0;
  for (char *p = path + 1; *p; p++) if (*p == '/') { *p = 0; mkdir(path, 0755); *p = '/'; }
  hold_file(path);
  t->path = path; t->fd = open(path, O_RDWR | O_CREAT | O_CLOEXEC | O_APPEND, 0644); if (t->fd < 0) bad_log(path, strerror(errno));
  if (flock(t->fd, LOCK_EX | LOCK_NB)) bad_log(path, "another worker has this file");
  struct stat st; fstat(t->fd, &st); size_t n = 0, size = (size_t)st.st_size; char *b = malloc(size + 1);
  while (n < size) { moment++; ssize_t k = read(t->fd, b + n, size - n); if (k <= 0) break; n += (size_t)k; }
  Table last = {0}; typedef struct { char *p; size_t n; Str v; } Line; size_t lines = 0, end = 0;
  for (size_t i = 0; i < n;) {
    char *nl = memchr(b + i, '\n', n - i); if (!nl) break; // the worker stopped in the middle of a line: nobody heard of it
    In in = {b + i, nl, c->rg, NULL, 0}; Str k, key, v = {0}; bool ok = take(&in, '{') && get_str(&in, &k) && take(&in, ':') && get_str(&in, &key);
    if (ok && take(&in, ',')) ok = get_str(&in, &k) && take(&in, ':') && get_skip(&in, &v);
    if (!ok || !take(&in, '}')) bad_log(path, "a line of this file is not one that a worker wrote");
    if (v.n) { Line *l = malloc(sizeof *l); *l = (Line){b + i, (size_t)(nl + 1 - (b + i)), v}; table_set(&last, key, l); } else table_delete(&last, key);
    lines++; i = end = (size_t)(nl + 1 - b);
  }
  if (end < n && ftruncate(t->fd, (off_t)end)) bad_log(path, strerror(errno));
  int64_t all_n; Entry **all = table_all(c, &last, &all_n);
  for (int64_t i = 0; i < all_n; i++) if (!set(c, all[i]->key, ((Line *)all[i]->value)->v)) bad_log(path, "a value in this file does not have the type of the resource any more");
  if (lines > last.n * 2 + 1000) { // most lines are of the past: a file with the rest takes its place
    char part[1100]; snprintf(part, sizeof part, "%s.new", path); int fd = open(part, O_RDWR | O_CREAT | O_TRUNC | O_CLOEXEC | O_APPEND, 0644); Buf o = {0};
    for (int64_t i = 0; i < all_n; i++) { Line *l = all[i]->value; put_raw(&o, l->p, l->n); }
    bool ok = fd >= 0 && write(fd, o.p, o.n) == (ssize_t)o.n && !fsync(fd) && !flock(fd, LOCK_EX | LOCK_NB) && !rename(part, path);
    if (ok) { close(t->fd); t->fd = fd; } else if (fd >= 0) { close(fd); unlink(part); }
    free(o.p);
  }
  for (size_t i = 0; i < last.cap; i++) if (last.slots[i] && last.slots[i] != GONE) { free(last.slots[i]->value); free((void *)last.slots[i]->key.p); free(last.slots[i]); }
  table_free(&last); free(b); t->next_log = logs; logs = t;
}


Entry **table_all(Ctx *c, Table *t, int64_t *n) {
  looked_in = true;
  Entry **v = alloc(c, (t->n + 1) * sizeof *v); int64_t k = 0;
  if (t->ordered > t->n * 2 + 64) close_ranks(t);
  for (size_t i = 0; i < t->ordered; i++) if (t->order[i]) v[k++] = t->order[i];
  *n = k; return v;
}
static int by_text(const void *a, const void *b) { return str_cmp(*(const Str *)a, *(const Str *)b); }
static int by_key(const void *a, const void *b) { return str_cmp((*(Entry *const *)a)->key, (*(Entry *const *)b)->key); }
Entry **table_said(Ctx *c, Table *t, int64_t *n) { Entry **v = table_all(c, t, n); qsort(v, (size_t)*n, sizeof *v, by_key); return v; }
Str *folder_all(Ctx *c, Str folder, int64_t *n) {
  looked_in = true;
  char d[1024]; snprintf(d, sizeof d, "%.*s", (int)folder.n, folder.p); *n = 0;
  DIR *dir = opendir(d); if (!dir) return NULL;
  size_t cap = 16; Str *v = alloc(c, cap * sizeof *v);
  moment++; for (struct dirent *e; (e = readdir(dir));) {
    size_t len = strlen(e->d_name); if (len < 6 || e->d_name[0] == '.' || strcmp(e->d_name + len - 5, ".json")) continue;
    if ((size_t)*n == cap) { Str *w = alloc(c, cap * 2 * sizeof *w); memcpy(w, v, cap * sizeof *w); v = w; cap *= 2; }
    v[(*n)++] = str_of_buf(c, e->d_name, len - 5);
  }
  closedir(dir); qsort(v, (size_t)*n, sizeof *v, by_text); return v;
}
Str env_or(const char *key, const char *otherwise) { const char *v = getenv(key); if (!v || !*v) v = otherwise; return (Str){v, (int64_t)strlen(v)}; }
static void folder_path(Ctx *c, Str folder, Str key, char *o, size_t cap) {
  looked_in = true;
  bool ok = key.n > 0 && key.n < 200 && key.p[0] != '.';
  for (int64_t i = 0; i < key.n; i++) if (key.p[i] == '/' || key.p[i] == 0 || key.p[i] == '\\') ok = false;
  if (!ok || (size_t)(folder.n + key.n) + 32 > cap) iii_fail(c, S("invalid_key"), S("a key of a folder is a plain name"));
  snprintf(o, cap, "%.*s/%.*s.json", (int)folder.n, folder.p, (int)key.n, key.p);
}
bool folder_get(Ctx *c, Str folder, Str key, Str *text) {
  char path[1024]; folder_path(c, folder, key, path, sizeof path);
  int fd = open(path, O_RDONLY | O_CLOEXEC);
  if (fd < 0) { if (errno == ENOENT) return false; iii_fail(c, S("io"), S("the file can not be read")); }
  struct stat st; fstat(fd, &st); char *o = alloc(c, (size_t)st.st_size); size_t n = 0;
  while (n < (size_t)st.st_size) { moment++; ssize_t k = read(fd, o + n, (size_t)st.st_size - n); if (k <= 0) break; n += (size_t)k; }
  close(fd); *text = (Str){o, (int64_t)n}; return true;
}
void folder_set(Ctx *c, Str folder, Str key, Str text) {
  char path[1024], part[1060]; folder_path(c, folder, key, path, sizeof path);
  snprintf(part, sizeof part, "%s.%llx.part", path, (unsigned long long)rnd());
  int fd = open(part, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0644);
  if (fd < 0 && errno == ENOENT) {
    char d[1024]; snprintf(d, sizeof d, "%.*s", (int)folder.n, folder.p);
    for (char *p = d + 1; *p; p++) if (*p == '/') { *p = 0; mkdir(d, 0755); *p = '/'; }
    mkdir(d, 0755); fd = open(part, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0644);
  }
  bool ok = fd >= 0; int64_t n = 0;
  while (ok && n < text.n) { ssize_t k = write(fd, text.p + n, (size_t)(text.n - n)); if (k < 0) ok = false; else n += k; }
  if (fd >= 0) close(fd);
  if (!ok || rename(part, path)) { unlink(part); iii_fail(c, S("io"), S("the file can not be written")); }
}
bool folder_delete(Ctx *c, Str folder, Str key) { char path[1024]; folder_path(c, folder, key, path, sizeof path); if (unlink(path) == 0) return true; if (errno == ENOENT) return false; iii_fail(c, S("io"), S("the file can not be deleted")); }

// ───────────────────────── calls we answer
static Invocation *spare_inv;
static void trace_end(Ctx *c, Invocation *v);
static int helper; static volatile sig_atomic_t stop; static void ran(Fn *t, int64_t ns);
static void life_end(Ctx *c);
static void finish(Ctx *c, size_t frame, size_t head) {
  Invocation *v = c->inv; int64_t ns = v->timed ? mono() - slice_at + (c->fiber ? c->fiber->ns : 0) : 0;
  if (v->boxes) boxes_end(v);
  if (v->traced) trace_end(c, v);
  if (v->slot || v->answered) (void)0;
  else if (!v->answers) { tx.n = frame; frame_open = false; }
  else { (void)head; put_c(&tx, '}'); frame_end(frame, 1); }
  if (v->streams) streams_end(v); // it can write too, so not in the middle of the answer
  if (!v->answers && v->conn && (v->conn->part->start || v->conn->part->stop)) life_end(c);
  if (v->timed) { ran(v->timed, ns); if (c->fiber) c->fiber->timed = false; }
  if (v->prev) v->prev->next = v->next; else oldest = v->next;
  if (v->next) v->next->prev = v->prev; else newest = v->prev;
  region_drop(&v->rg); region_drop(&v->late); v->seq = 0; free(v->marks.p); free(v->shown.p); v->marks = v->shown = (Buf){0}; v->wrong = (Str){0};
  v->next = spare_inv; spare_inv = v;
  if (retired) sweep();
}
// What the engine shows of a call: one span for each that has a trace, and what it prints. They go out together, ten times a second.
static bool telemetry; static int64_t told_at;
static int64_t wall_ns(void) { struct timespec t; clock_gettime(CLOCK_REALTIME, &t); return (int64_t)t.tv_sec * 1000000000 + t.tv_nsec; }
static void hex_write(char *p, uint64_t v) { for (int i = 0; i < 16; i++) p[i] = "0123456789abcdef"[v >> (60 - 4 * i) & 15]; }
// A trace of its own. Not in the region of the call: a loop gives that back.
static void trace_make(Invocation *v) {
  char *t = v->made; memcpy(t, "00-", 3); hex_write(t + 3, rnd() | 1); hex_write(t + 19, rnd()); t[35] = '-'; hex_write(v->span, rnd() | 1); memcpy(t + 36, v->span, 16); memcpy(t + 52, "-01", 3);
  v->trace = (Str){t, 55}; v->traced = true; v->parent[0] = 0; if (!v->began) v->began = wall_ns();
}
// What a call took and answered, as the text that it is. The engine takes out what looks like a secret, of every worker in the same way.
static int64_t shown_most; // bytes of one value, 0 when none is shown
static void payload_put(Buf *b, const char *way, Str text, int ok) {
  bool cut = text.n > shown_most; if (cut) for (text.n = shown_most; text.n && (text.p[text.n] & 0xc0) == 0x80;) text.n--;
  put_lit(b, ",{\"timeUnixNano\":\""); put_int(b, wall_ns()); put_lit(b, "\",\"name\":\"iii.invocation."); put_raw(b, way, strlen(way));
  put_lit(b, "\",\"attributes\":[{\"key\":\"iii.payload.json\",\"value\":{\"stringValue\":"); put_str(b, text.n ? text : S("null"));
  if (cut) { b->n--; put_lit(b, "...\\\"[TRUNCATED]\\\"\""); }
  put_lit(b, "}},{\"key\":\"iii.payload.truncated\",\"value\":{\"boolValue\":"); if (cut) put_lit(b, "true"); else put_lit(b, "false");
  if (ok >= 0) { put_lit(b, "}},{\"key\":\"iii.payload.ok\",\"value\":{\"boolValue\":"); if (ok) put_lit(b, "true"); else put_lit(b, "false"); }
  put_lit(b, "}}]}");
}
static void trace_from(Invocation *v) { if (v->traced && shown_most && !v->f->hidden) payload_put(&v->shown, "input", v->data, -1); }
static void trace_start(Invocation *v);
static void trace_begin(Invocation *v) { if (telemetry) { trace_start(v); trace_from(v); } }
static void trace_start(Invocation *v) {
  // What a call without a trace calls goes together all the same.
  v->began = wall_ns(); if (!v->trace.n && v->f->calls && v->f->id) { trace_make(v); return; }
  if (v->trace.n != 55 || v->trace.p[54] != '1') return;
  v->traced = true; memcpy(v->parent, v->trace.p + 36, 16); hex_write(v->span, rnd() | 1);
  if (v->f->calls) memcpy((char *)v->trace.p + 36, v->span, 16); // its own copy: the calls it makes are below it
}
// `{"a":1}` as attributes, each with a comma in front.
static void otel_value(Buf *b, Str v);
static void marks_put(Buf *b, Str all) {
  Region none = {0}; In in = {all.p, all.p + all.n, &none, NULL, 0}; Str k, x;
  if (take(&in, '{') && !take(&in, '}')) do {
    ws(&in); const char *at = in.p; if (!get_str(&in, &k)) break;
    Str name = {at, in.p - at}; if (!take(&in, ':') || !get_skip(&in, &x)) break;
    if (*x.p == 'n') continue; // nothing to show
    put_lit(b, ",{\"key\":"); put_raw(b, name.p, (size_t)name.n); put_lit(b, ",\"value\":"); otel_value(b, x); put_c(b, '}');
  } while (take(&in, ','));
  region_drop(&none);
}
static void bag_marks(Buf *b, Str bag) { // each name of the baggage too, so that the spans of one turn are found by it
  Str rest = bag, k, v;
  while (bag_next(&rest, &k, &v)) {
    put_lit(b, ",{\"key\":"); put_str(b, k); put_lit(b, ",\"value\":{\"stringValue\":\"");
    for (int64_t i = 0; i < v.n; i++) { int x = -1; if (v.p[i] == '%' && i + 2 < v.n && (x = hex2(v.p + i + 1)) >= 0) i += 2; unsigned char ch = (unsigned char)(x >= 0 ? x : v.p[i]); if (ch == '"' || ch == '\\') { put_c(b, '\\'); put_c(b, (char)ch); } else if (ch >= 32) put_c(b, (char)ch); }
    put_lit(b, "\"}}");
  }
}
bool trace_mark(Ctx *c, Str all, int l) { (void)l; if (c->inv->traced) marks_put(&c->inv->marks, all); return true; }
bool trace_wrong(Ctx *c, Str why, int l) { (void)l; c->inv->wrong = copy_to(&c->inv->late, why); return true; }
static void trace_end(Ctx *c, Invocation *v) {
  Buf *b = &v->conn->spans; bool bad_ = c->fail_code.n || c->err || v->wrong.n; if (!b->n) told_at = tick_ms();
  put_lit(b, ",{\"traceId\":\""); put_raw(b, v->trace.p + 3, 32); put_lit(b, "\",\"spanId\":\""); put_raw(b, v->span, 16); if (v->parent[0]) { put_lit(b, "\",\"parentSpanId\":\""); put_raw(b, v->parent, 16); }
  put_lit(b, "\",\"name\":\"execute "); put_raw(b, v->f->id, strlen(v->f->id)); put_lit(b, "\",\"kind\":1,\"startTimeUnixNano\":\""); put_int(b, v->began); put_lit(b, "\",\"endTimeUnixNano\":\""); put_int(b, wall_ns());
  put_lit(b, "\",\"status\":{\"code\":"); put_int(b, bad_ ? 2 : 1); if (c->fail_code.n || v->wrong.n) { put_lit(b, ",\"message\":"); put_str(b, c->fail_code.n ? c->fail_msg : v->wrong); }
  put_lit(b, "},\"attributes\":["); size_t from = b->n; bag_marks(b, v->bag); if (v->marks.n) put_raw(b, v->marks.p, v->marks.n);
  if (b->n > from) { memmove(b->p + from, b->p + from + 1, b->n - from - 1); b->n--; }
  put_lit(b, "],\"events\":["); if (v->shown.n) {
    static Buf e; e.n = 0;
    if (c->fail_code.n) { put_lit(&e, "{\"error\":"); put_str(&e, c->fail_msg); put_c(&e, '}'); }
    else if (c->err) { v->conn->part->write_error(c, &e); if (e.n && *e.p == ',') *e.p = '{'; put_c(&e, '}'); }
    if (e.n) payload_put(&v->shown, "output", (Str){e.p, (int64_t)e.n}, 0); else if (!v->answered) payload_put(&v->shown, "output", (Str){answer.p, (int64_t)answer.n}, 1);
    put_raw(b, v->shown.p + 1, v->shown.n - 1);
  }
  put_lit(b, "],\"links\":[]}");
}
// A value of JSON, as telemetry writes one.
static void otel_value(Buf *b, Str v) {
  static Region none; In in = {v.p, v.p + v.n, &none, NULL, 0}; Str k, x; bool first = true;
  switch (v.n ? *v.p : 'n') {
    case '{':
      put_lit(b, "{\"kvlistValue\":{\"values\":["); take(&in, '{');
      if (!take(&in, '}')) do {
        ws(&in); const char *at = in.p; if (!get_str(&in, &k)) break;
        Str name = {at, in.p - at}; if (!take(&in, ':') || !get_skip(&in, &x)) break;
        if (!first) put_c(b, ',');
        first = false; put_lit(b, "{\"key\":"); put_raw(b, name.p, (size_t)name.n); put_lit(b, ",\"value\":"); otel_value(b, x); put_c(b, '}');
      } while (take(&in, ','));
      put_lit(b, "]}}"); return;
    case '[':
      put_lit(b, "{\"arrayValue\":{\"values\":["); take(&in, '[');
      if (!take(&in, ']')) do { if (!get_skip(&in, &x)) break; if (!first) put_c(b, ','); first = false; otel_value(b, x); } while (take(&in, ','));
      put_lit(b, "]}}"); return;
    case '"': put_lit(b, "{\"stringValue\":"); put_raw(b, v.p, (size_t)v.n); put_c(b, '}'); return;
    case 't': case 'f': put_lit(b, "{\"boolValue\":"); put_raw(b, v.p, (size_t)v.n); put_c(b, '}'); return;
    case 'n': put_lit(b, "{}"); return;
    default:
      if (memchr(v.p, '.', (size_t)v.n) || memchr(v.p, 'e', (size_t)v.n) || memchr(v.p, 'E', (size_t)v.n)) { put_lit(b, "{\"doubleValue\":"); put_raw(b, v.p, (size_t)v.n); put_c(b, '}'); }
      else { put_lit(b, "{\"intValue\":\""); put_raw(b, v.p, (size_t)v.n); put_lit(b, "\"}"); }
  }
}
static void log_add(int level, Str text, Str data) {
  Invocation *v = cur ? cur->inv : NULL;
  // A call that came without a trace gets one when it has something to say.
  if (v && v->conn && !v->traced && !v->trace.n && telemetry && v->f->id) trace_make(v);
  bool in = v && v->traced;
  Buf *b = &(v && v->conn ? v->conn : on)->logs; int64_t t = wall_ns();
  put_lit(b, ",{\"timeUnixNano\":\""); put_int(b, t); put_lit(b, "\",\"observedTimeUnixNano\":\""); put_int(b, t); put_lit(b, "\",\"severityNumber\":"); put_int(b, level);
  const char *name = level < 9 ? "DEBUG" : level < 13 ? "INFO" : level < 17 ? "WARN" : "ERROR";
  put_lit(b, ",\"severityText\":\""); put_raw(b, name, strlen(name)); put_lit(b, "\",\"body\":{\"stringValue\":"); put_str(b, text); put_lit(b, "},\"attributes\":[");
  if (data.n) { put_lit(b, "{\"key\":\"log.data\",\"value\":"); otel_value(b, data); put_c(b, '}'); }
  put_c(b, ']');
  if (in) { put_lit(b, ",\"traceId\":\""); put_raw(b, v->trace.p + 3, 32); put_lit(b, "\",\"spanId\":\""); put_raw(b, v->span, 16); put_c(b, '"'); }
  put_c(b, '}');
}
static void log_line(const char *p, size_t n) {
  Invocation *v = cur ? cur->inv : NULL; if (!v || !v->traced) return;
  while (n && p[n - 1] == '\n') n--;
  if (n) log_add(9, (Str){p, (int64_t)n}, (Str){0});
}
void log_say(int level, Str text, Str data) {
  if (telemetry && on) { log_add(level, text, data); return; }
  const char *name = level < 9 ? "debug" : level < 13 ? "info" : level < 17 ? "warn" : "error";
  if (!test_run) fprintf(stderr, "%s: %.*s%s%.*s\n", name, (int)text.n, text.p, data.n ? " " : "", (int)data.n, data.p);
}
static void told(Buf *b, const char *kind, const char *head, const char *list) {
  if (!b->n) return;
  size_t at = frame_begin(); put_raw(&tx, kind, 4); put_raw(&tx, head, strlen(head)); put_lit(&tx, "[{\"resource\":{\"attributes\":[{\"key\":\"service.name\",\"value\":{\"stringValue\":"); put_str(&tx, (Str){on->part->name, (int64_t)strlen(on->part->name)});
  put_raw(&tx, list, strlen(list)); put_raw(&tx, b->p + 1, b->n - 1); put_lit(&tx, "]}]}]}"); frame_end(at, 2); b->n = 0;
}
static void trace_tell(bool all) {
  if (!all && on->spans.n + on->logs.n < 1 << 18) return;
  told(&on->spans, "OTLP", "{\"resourceSpans\":", "}}]},\"scopeSpans\":[{\"scope\":{\"name\":\"iii\"},\"spans\":[");
  told(&on->logs, "LOGS", "{\"resourceLogs\":", "}}]},\"scopeLogs\":[{\"scope\":{\"name\":\"iii\"},\"logRecords\":[");
}
static Buf answer; // of a function that waited: other frames are written meanwhile
// ───────────────────────── streams
typedef struct Item { struct Item *next; size_t n, at; bool raw; char p[]; } Item; // some lines of JSON, or a text as it is. `raw`: the bytes of a `Bytes`
struct Stream { Stream *next; Invocation *inv; Task *task; Fiber *reader, *writer; Item *first, **last; size_t held; Chan *chan; Buf b; int64_t credit; Str code, msg; bool ended, failed, closed, shared, remote, sink, full, stopped; int8_t state; char id[40], key[80]; };
enum { AHEAD = 1 << 16, PENDING = 1 << 18 };
static bool chan_open(Stream *s, bool writer);
static void chan_send(Stream *s, const char *p, size_t n, bool raw), chan_end(Stream *s, bool failed), chan_more(Stream *s);
static bool chan_full(Stream *s); static void test_say(Stream *s, const char *type, const char *key, const char *p, size_t n);
static void wake_one(Fiber **f) {
  Fiber *g = *f; if (!g) return;
  *f = NULL; if (!g->naps) { wake(g); return; }
  g->naps = false;
  if (g->slot >= 0) { Slot *q = &slots[g->slot]; if (q->used && !q->done && q->gen == g->gen) settle(q, (Reply){.ok = true, .value = S("null")}); return; }
  for (int i = 0; i < naps_n; i++) if (naps[i].f == g) { naps[i] = naps[--naps_n]; break; }
  wake(g);
}
static Stream *read_by(Ctx *c) {
  Stream *s = c->out; Fiber *f = c->fiber; if (!s || f->cleans) return NULL;
  if (s->closed) iii_fail(c, (Str){cut_off, 13}, S("nobody reads this stream any more"));
  s->writer = f; f->naps = true; return s;
}
static void reader_back(Ctx *c, Stream *s) { if (s) { c->fiber->naps = false; s->writer = NULL; } }
static void reader_left(Ctx *c, Stream *s) { reader_back(c, s); if (s && s->closed) iii_fail(c, (Str){cut_off, 13}, S("nobody reads this stream any more")); }
static Stream *stream_new(Invocation *v) { Stream *s = calloc(1, sizeof *s); s->inv = v; s->last = &s->first; s->next = v->streams; v->streams = s; return s; }
static void item_add(Stream *s, const char *p, size_t n, bool raw) {
  if (s->closed) return;
  Item *i = malloc(sizeof *i + n + 1); i->next = NULL; i->n = n; i->at = 0; i->raw = raw; memcpy(i->p, p, n); i->p[n] = 0; *s->last = i; s->last = &i->next; s->held += n + 1; wake_one(&s->reader);
}
static void items_free(Stream *s) { for (Item *i; (i = s->first);) { s->first = i->next; free(i); } s->last = &s->first; s->held = 0; }
Stream *stream_start(Ctx *c, void (*f)(Ctx *, void *, int64_t), void *env) {
  Stream *s = stream_new(c->inv); Task *t = s->task = task_start(c, f, env); t->stream = s; t->joined = true; task_begin(t);
  while (!s->first && !s->ended) { s->reader = c->fiber; park(); }
  if (s->ended && t->failed) iii_fail(c, t->code, t->msg); // it failed before there was anything: so does the call
  if (s->ended && t->err) { c->err = t->err; c->errv = t->errv; }
  return s;
}
static void stream_end(Ctx *c, Task *t) {
  Stream *s = t->stream; s->ended = true; Region *rg = &s->inv->rg;
  if (t->failed) { s->failed = true; s->code = t->code; s->msg = t->msg; }
  else if (c->err) {
    static Buf e; e.n = 0; on->part->write_error(c, &e); s->failed = true; s->msg = S("the stream ended with an error"); s->code = S("stream_failed");
    if (e.n > 9) { Str o = {e.p + 9, (int64_t)e.n - 9}; Str code = inside_of(o, "code"); if (code.n) s->code = copy_to(rg, code); s->msg = copy_to(rg, o); }
  }
  wake_one(&s->reader);
}
Buf *yield_begin(Ctx *c) { c->out->b.n = 0; return &c->out->b; }
void yield_end(Ctx *c) {
  Stream *s = c->out; put_c(&s->b, '\n'); item_add(s, s->b.p, s->b.n, false);
  while (s->first && !s->closed) { s->writer = c->fiber; park(); } // it goes on when somebody took this one
  if (s->closed) iii_fail(c, (Str){cut_off, 13}, S("nobody reads this stream any more"));
}
// Waits for the next item. Gives false at the end.
static bool stream_wait(Ctx *c, Stream *s) {
  if (s->stopped) return false;
  if (s->closed) iii_fail(c, S("stream_over"), S("this stream was read before: it has one reader"));
  if (s->remote && !s->chan && !chan_open(s, false)) iii_fail(c, S("stream_lost"), S("the engine does not know this stream any more"));
  while (!s->first) {
    if (s->ended || s->closed) { if (s->failed) iii_fail(c, s->code, s->msg); return false; }
    if (s->remote) chan_more(s);
    Stream *o = read_by(c); c->fiber->naps = false; s->reader = c->fiber; park(); s->reader = NULL; reader_left(c, o);
  }
  return true;
}
static void item_drop(Stream *s) { Item *i = s->first; s->first = i->next; if (!s->first) s->last = &s->first; s->held -= i->n + 1; free(i); wake_one(&s->writer); }
// The next line, in the memory of the reader.
static Str line_take(Ctx *c, Stream *s) {
  Item *i = s->first; char *p = i->p + i->at, *e = memchr(p, '\n', i->n - i->at); size_t n = e ? (size_t)(e - p) : i->n - i->at;
  Str l = copy_to(c->rg, (Str){p, (int64_t)n}); i->at += n + (e != NULL); if (i->at >= i->n) item_drop(s); return l;
}
// For elements that can be `Bytes`, which others send as they are.
bool stream_mixed(Ctx *c, Stream *s, bool (*load)(In *, void *), void *at) {
  if (!stream_wait(c, s)) return false;
  if (!s->first->raw) return stream_next(c, s, load, at);
  static Buf b; b.n = 0; put_b64(&b, (Str){s->first->p, (int64_t)s->first->n}); item_drop(s);
  In in = {b.p, b.p + b.n, c->rg, NULL, 0}; if (UNLIKELY(!load(&in, at))) iii_fail(c, S("invalid_stream"), S("an element does not have the type that this stream has")); return true;
}
bool stream_next(Ctx *c, Stream *s, bool (*load)(In *, void *), void *at) {
  for (;;) {
    if (!stream_wait(c, s)) return false;
    Str l = line_take(c, s); if (!l.n) continue;
    In in = {l.p, l.p + l.n, c->rg, NULL, 0}; if (UNLIKELY(!load(&in, at))) iii_fail(c, S("invalid_stream"), S("an element does not have the type that this stream has"));
    return true;
  }
}
// The next element as JSON, for who wants no failure of it and does not wait for ever. Without one, `state` says why: 0 over, 1 not yet, 2 broken.
bool stream_take(Ctx *c, Stream *s, int64_t within, Str *out, int l) {
  (void)l; s->state = 0; if (s->stopped) return false;
  if (s->closed && !s->ended) iii_fail(c, S("stream_over"), S("this stream was read before: it has one reader"));
  if (s->remote && !s->chan && !s->ended && !chan_open(s, false)) { s->state = 2; s->msg = S("the engine does not know this stream any more"); return false; }
  for (;;) {
    while (!s->first) {
      if (s->ended || s->closed) { if (s->failed) s->state = 2; return false; }
      if (s->remote) chan_more(s);
      if (!within) { s->state = 1; return false; }
      Stream *o = read_by(c); Fiber *f = s->reader = c->fiber;
      if (within < 0) { f->naps = false; park(); s->reader = NULL; reader_left(c, o); continue; }
      f->naps = true; f->slot = -1;
      if (test_run && sock >= 0) { Pending p; size_t a = call_begin(c, S("engine::test::sleep"), &p); put_int(&tx, within); call_end(a); slots[p.slot].until = INT64_MAX; f->slot = p.slot; f->gen = slots[p.slot].gen; call_wait(c, p); }
      else wait_out(c, within);
      f->naps = false; s->reader = NULL; reader_left(c, o);
      if (!s->first && !s->ended && !s->closed) { s->state = 1; return false; }
    }
    static Buf b; b.n = 0;
    if (s->first->raw) { put_b64(&b, (Str){s->first->p, (int64_t)s->first->n}); item_drop(s); *out = copy_to(c->rg, (Str){b.p, (int64_t)b.n}); return true; }
    Str t = line_take(c, s), x; if (!t.n) continue;
    In in = {t.p, t.p + t.n, c->rg, NULL, 0}; if (get_skip(&in, &x)) { ws(&in); if (in.p == in.e) { *out = t; return true; } }
    put_str(&b, t); *out = copy_to(c->rg, (Str){b.p, (int64_t)b.n}); return true;
  }
}
int64_t stream_state(Ctx *c, Stream *s, int l) { (void)c; (void)l; return s->state; }
Str stream_why(Ctx *c, Stream *s, int l) { (void)l; return copy_to(c->rg, s->msg); }
// What is no JSON is a piece of text as it is: other languages write a stream so.
bool stream_text(Ctx *c, Stream *s, Str *at) {
  if (!stream_wait(c, s)) return false;
  if (s->first->p[s->first->at] != '"') { *at = copy_to(c->rg, (Str){s->first->p, (int64_t)s->first->n}); item_drop(s); return true; }
  Str l = line_take(c, s); In in = {l.p, l.p + l.n, c->rg, NULL, 0}; if (!get_str(&in, at)) *at = l;
  return true;
}
void stream_close(Ctx *c, Stream *s) {
  (void)c; if (s->closed) return;
  s->closed = true; items_free(s); wake_one(&s->writer); wake_one(&s->reader);
  if (s->remote) { if (!s->chan) chan_open(s, false); if (s->chan) chan_end(s, false); }
}
// Who reads it has its end now, also in the middle.
void stream_stop(Ctx *c, Stream *s) { s->stopped = true; stream_close(c, s); }
static void stream_drop(Task *t, Fiber *by) { if (t->by == by && !t->stream->shared && t->stream->task == t) stream_close(NULL, t->stream); }
static void streams_cut(Invocation *v) { for (Stream *s = v->streams; s; s = s->next) if (!v->answered || !s->shared) stream_close(NULL, s); }
static void streams_end(Invocation *v) { for (Stream *s; (s = v->streams);) { stream_close(NULL, s); if (s->chan) chan_end(s, false); v->streams = s->next; free(s->b.p); free(s); } }
// `full` tells who writes the connection that somebody waits for room there, and not for the next element.
static void room_wait(Ctx *c, Stream *s) { while (!s->closed && chan_full(s)) { s->full = true; s->reader = c->fiber; park(); s->full = false; } }
// Writes a stream to the other worker, as fast as that one reads.
static void pump(Ctx *c, void *env, int64_t i) {
  Stream *s = *(Stream **)env; (void)i;
  while (!s->closed) {
    while (!s->first && !s->ended && !s->closed) { s->reader = c->fiber; park(); }
    if (!s->first || s->closed) break;
    room_wait(c, s);
    if (s->closed) break;
    chan_send(s, s->first->p, s->first->n, s->first->raw); item_drop(s);
  }
  if (s->chan) chan_end(s, s->failed);
  stream_close(c, s);
}
void stream_share(Ctx *c, Stream *s) {
  if (s->closed || s->shared) iii_fail(c, S("stream_over"), S("this stream was read before: it has one reader"));
  s->shared = true;
  if (s->remote && !s->chan) { s->closed = true; return; } // it came from another worker, and goes on as it is
  Pending p; size_t at = call_begin(c, S("engine::channels::create"), &p); put_lit(&tx, "{}"); call_end(at);
  Reply r = call_wait(c, p); if (!r.ok) reply_fail(c, r);
  Str w = part_of(r.value, "writer"), id = inside(part_of(w, "channel_id")), key = inside(part_of(w, "access_key"));
  if (!id.n || id.n >= (int64_t)sizeof s->id || key.n >= (int64_t)sizeof s->key) iii_fail(c, S("stream_lost"), S("the engine gave no channel"));
  memcpy(s->id, id.p, (size_t)id.n); memcpy(s->key, key.p, (size_t)key.n);
  if (!chan_open(s, true)) iii_fail(c, S("stream_lost"), S("the engine did not open the channel"));
  Stream **env = alloc(c, sizeof *env); *env = s; Task *t = task_start(c, pump, env); t->joined = true; task_begin(t);
}
void put_stream(Buf *b, const Stream *s) {
  put_lit(b, "{\"channel_id\":\""); put_raw(b, s->id, strlen(s->id)); put_lit(b, "\",\"access_key\":\""); put_raw(b, s->key, strlen(s->key)); put_lit(b, "\",\"direction\":\"read\"}");
}
bool get_stream(In *in, Stream **at) {
  Str o; if (!get_skip(in, &o)) return false;
  Str id = inside(part_of(o, "channel_id")), key = inside(part_of(o, "access_key"));
  if (!id.n || id.n >= 40 || key.n >= 80) return bad(in, "a stream is needed");
  Stream *s = *at = stream_new(cur->inv); s->remote = true; memcpy(s->id, id.p, (size_t)id.n); memcpy(s->key, key.p, (size_t)key.n); return true;
}
// A stream that this program made itself, and reads.
Stream *stream_of(Ctx *c, Str id, Str key, int l) {
  (void)l; if (!id.n || id.n >= 40 || key.n >= 80) iii_fail(c, S("stream_lost"), S("this is no stream"));
  Stream *s = stream_new(c->inv); s->remote = true; memcpy(s->id, id.p, (size_t)id.n); memcpy(s->key, key.p, (size_t)key.n); return s;
}
// The end of a stream that a caller reads, which this call writes to: text by text, each one as it is. It ends with the call.
static Stream *sink(Ctx *c, Str id, Str key) {
  for (Stream *s = c->inv->streams; s; s = s->next) if (s->sink && (int64_t)strlen(s->id) == id.n && !memcmp(s->id, id.p, (size_t)id.n)) return s;
  if (!id.n || id.n >= 40 || key.n >= 80 || memchr(id.p, 0, (size_t)id.n)) return NULL;
  Stream *s = stream_new(c->inv); s->sink = true; memcpy(s->id, id.p, (size_t)id.n); memcpy(s->key, key.p, (size_t)key.n);
  if (!chan_open(s, true)) s->closed = true; else if (test_run) test_say(s, "streamopen", NULL, NULL, 0);
  return s;
}
bool sink_send(Ctx *c, Str id, Str key, Str text, int l) {
  (void)l; Stream *s = sink(c, id, key); if (!s) return false;
  room_wait(c, s);
  if (s->closed || !text.n) return !s->closed;
  chan_send(s, text.p, (size_t)text.n, false); return true;
}
// Nothing but bytes, as a binary message. In a test they go as JSON, as all there does.
bool sink_bytes(Ctx *c, Str id, Str key, Str b, int l) {
  Stream *s = sink(c, id, key); if (!s) return false;
  if (test_run) { Buf t = {0}; put_b64(&t, b); Str j = copy_to(c->rg, (Str){t.p, (int64_t)t.n}); free(t.p); return sink_send(c, id, key, j, l); }
  room_wait(c, s); if (s->closed || !b.n) return !s->closed;
  chan_send(s, b.p, (size_t)b.n, true); return true;
}
bool sink_close(Ctx *c, Str id, Str key, int l) { (void)l; Stream *s = sink(c, id, key); if (!s || s->closed) return false; stream_close(c, s); if (s->chan) chan_end(s, false); return true; }
static size_t answer_head(Invocation *v);
void stream_answer(Ctx *c, Stream *s) {
  Invocation *v = c->inv; stream_share(c, s); v->answered = true;
  if (v->slot) { static Buf b; b.n = 0; put_stream(&b, s); Slot *q = &slots[v->slot - 1]; if (q->used && !q->done && q->gen == v->gen) slot_done(q, (Str){b.p, (int64_t)b.n}, (Str){0}); return; }
  if (!v->answers) return;
  size_t at = answer_head(v); put_lit(&tx, ",\"result\":"); put_stream(&tx, s); put_c(&tx, '}'); frame_end(at, 1);
}
static size_t answer_head(Invocation *v) {
  size_t at = frame_begin();
  put_lit(&tx, "{\"type\":\"invocationresult\",\"invocation_id\":\""); put_raw(&tx, v->id, 36);
  put_lit(&tx, "\",\"function_id\":\""); put_raw(&tx, v->f->id, strlen(v->f->id)); put_c(&tx, '"');
  return at;
}
static void put_failure(Buf *b, Str code, Str msg) { put_lit(b, ",\"error\":{\"code\":"); put_str(b, code); put_lit(b, ",\"message\":"); put_str(b, msg); put_c(b, '}'); }
// To a caller in this program: no frame, no engine.
static void answer_here(Ctx *c, bool failed) {
  Invocation *v = c->inv; Slot *q = &slots[v->slot - 1]; static Buf e; e.n = 0;
  if (failed) put_failure(&e, c->fail_code, c->fail_msg); else if (c->err) v->conn->part->write_error(c, &e);
  if (q->used && !q->done && q->gen == v->gen) slot_done(q, (Str){answer.p, (int64_t)answer.n}, e.n ? (Str){e.p + 9, (int64_t)e.n - 9} : (Str){0});
  finish(c, 0, 0);
}
static void seekers_put(Ctx *c); static void own_end(Ctx *c, bool failed);
static void invoke(Ctx *c) {
  Invocation *volatile v = c->inv; void *land[LAND]; c->catch = land; cur = c;
  if (MARK(land)) {
    step_keep(c, &v->rg); streams_cut(v);
    if (c->clean) clean_to(c, NULL);
    if (v->tasks) tasks_wait(c);
    cur = NULL;
    if (v->own) { own_end(c, true); return; }
    if (v->answered) { finish(c, 0, 0); return; }
    if (v->slot) { answer_here(c, true); return; }
    size_t at = answer_head(v); put_failure(&tx, c->fail_code, c->fail_msg); finish(c, at, 0); return;
  }
  // `run` calls the function, which can wait, and only then empties `answer` and writes to it; nothing waits after that.

  v->f->run(c, v->given.n > 2 ? v->f->all ? given_beside(c, v) : json_over(c, v->given, v->data, 0) : v->data, &answer); cur = NULL; c->fail_code = (Str){0};
  if (v->own) { own_end(c, false); return; }
  if (v->answered) { finish(c, 0, 0); return; }
  if (v->slot) { answer_here(c, false); return; }
  size_t at = answer_head(v);
  if (c->err) v->conn->part->write_error(c, &tx); else { put_lit(&tx, ",\"result\":"); put_raw(&tx, answer.p, answer.n); }
  if (v->f->seek || v->f->event) seekers_put(c);
  finish(c, at, 0);
}
static void invoke_body(Fiber *f) { Invocation *v = f->arg; f->ctx = (Ctx){.rg = &v->rg, .inv = v, .fiber = f}; invoke(&f->ctx); }
static Fn **by_hash; static uint32_t by_mask, by_n;
static Fn *find(Str id) { for (uint32_t i = (uint32_t)hash(id) & by_mask;; i = (i + 1) & by_mask) { Fn *f = by_hash[i]; if (!f) return NULL; if ((int64_t)strlen(f->f->id) == id.n && !memcmp(f->f->id, id.p, (size_t)id.n)) return f; } }
static void find_put(Fn *f) { Str id = {f->f->id, (int64_t)strlen(f->f->id)}; uint32_t k = (uint32_t)hash(id) & by_mask; while (by_hash[k]) k = (k + 1) & by_mask; by_hash[k] = f; by_n++; }
static void find_size(uint32_t cap, const Fn *out) { Fn **was = by_hash; uint32_t n = was ? by_mask + 1 : 0; by_hash = calloc(cap, sizeof *by_hash); by_mask = cap - 1; by_n = 0; for (uint32_t i = 0; i < n; i++) if (was[i] && was[i] != out) find_put(was[i]); free(was); }
static Str given_beside(Ctx *c, Invocation *v) { // `{"team": "x", "input": all that the caller sent}`
  Str d = v->data.n ? v->data : S("null"); size_t k = strlen(v->f->all), n = (size_t)v->given.n + k + (size_t)d.n + 5; char *p = region_alloc(c->rg, n), *q = p;
  memcpy(q, v->given.p, (size_t)v->given.n - 1); q += v->given.n - 1; *q++ = ','; *q++ = '"'; memcpy(q, v->f->all, k); q += k; *q++ = '"'; *q++ = ':'; memcpy(q, d.p, (size_t)d.n); q += d.n; *q++ = '}'; return (Str){p, q - p};
}
// What is offered while the program runs. One that is taken back stays in memory, since a call of it can still run.
static Fn *offers; static Buf offer_given;
static void offer_say(Fn *t) {
  uuid_write(t->pub, rnd(), rnd()); size_t at = frame_begin(); put_raw(&tx, t->f->registration, strlen(t->f->registration) - 1); put_lit(&tx, ",\"publication_id\":\""); put_raw(&tx, t->pub, 36); put_lit(&tx, "\"}"); frame_end(at, 1);
}
Buf *offer_begin(void) { offer_given.n = 0; return &offer_given; }
void offer_end(Ctx *c, const Function *f, Str id, Str about, Str metadata) {
  if (!id.n || memchr(id.p, 0, (size_t)id.n)) iii_fail(c, S("invalid_input"), S("the id of a function that is offered is empty or has a zero in it"));
  Fn *t = find(id); if (t && !t->given.p) iii_fail(c, S("invalid_input"), S("this program has a function with this id already"));
  Buf b = {0}; put_lit(&b, "{\"id\":"); put_str(&b, id); put_lit(&b, ",\"description\":"); put_str(&b, about.n ? about : (Str){f->id, (int64_t)strlen(f->id)});
  if (metadata.n) { put_lit(&b, ",\"metadata\":"); put_raw(&b, metadata.p, (size_t)metadata.n); }
  put_c(&b, ','); put_raw(&b, f->registration + 1, strlen(f->registration)); // and its zero
  Function *g = malloc(sizeof *g); *g = *f; char *name = malloc((size_t)id.n + 1); memcpy(name, id.p, (size_t)id.n); name[id.n] = 0; g->id = name; g->registration = b.p;
  if (!t) { t = calloc(1, sizeof *t); t->f = g; t->conn = on; t->more = offers; offers = t; if (by_n * 2 > by_mask) find_size((by_mask + 1) * 2, NULL); find_put(t); } else t->f = g;
  Str given = {malloc(offer_given.n), (int64_t)offer_given.n}; memcpy((char *)given.p, offer_given.p, offer_given.n); t->given = given;
  if (t->conn->up || test_run) offer_say(t);
}
bool offer_over(Ctx *c, Str id) {
  (void)c; Fn *t = find(id); if (!t || !t->given.p) return false;
  for (Fn **p = &offers; *p; p = &(*p)->more) if (*p == t) { *p = t->more; break; }
  find_size(by_mask + 1, t);
  if (t->conn->up) { size_t at = frame_begin(); put_lit(&tx, "{\"type\":\"unregisterfunction\",\"id\":"); put_str(&tx, id); put_c(&tx, '}'); frame_end(at, 1); }
  return true;
}
// Which observers this event is for. The engine then looks at their filters.
static void seekers_put(Ctx *c) {
  Invocation *v = c->inv; Str only = v->meta.n ? part_of(v->meta, "for_observer") : (Str){0};
  if (only.n) { put_lit(&tx, ",\"matched\":["); put_raw(&tx, only.p, (size_t)only.n); put_c(&tx, ']'); return; }
  if (!v->f->seek) return;
  Fn *f = find((Str){v->f->id, (int64_t)strlen(v->f->id)}); bool any = false; put_lit(&tx, ",\"matched\":[");
  for (Seeker *s = f->seekers; s; s = s->next) if (s->is == OB_THERE && v->f->seek(c, s->args, v->data)) { if (any) put_c(&tx, ','); any = true; put_raw(&tx, s->id.p, (size_t)s->id.n); }
  put_c(&tx, ']');
}
static Invocation *invocation(const Function *f) {
  Invocation *v = spare_inv; if (v) spare_inv = v->next; else v = malloc(sizeof *v);
  memset(v, 0, sizeof *v); v->conn = on; v->f = f; joins(v);
  return v;
}
// What this program starts by itself and answers to nobody: `f(x) with { wait: false }`, and who joins or leaves an event.
// It does not hold up the end of the worker, as what `start` leaves behind does not.
static Invocation *own_run(const Function *f, Str data) {
  Invocation *v = invocation(f); v->own = v->copies = v->stays = true; uuid_write(v->id, rnd(), rnd()); v->data = copy_to(&v->rg, data); wake(fiber_of(v, invoke_body, v)); return v;
}
void apart(Ctx *c, const Function *f, Str metadata, Str trace) {
  Invocation *by = c->inv; Conn *was = on; if (by->conn) use(by->conn);
  Invocation *v = own_run(f, (Str){offer_given.p, (int64_t)offer_given.n}); use(was);
  bool own = trace.n == 32 || trace.n == 55, more = next_bag.n; Str bag = bag_taken(c); if (own && !more) bag = S(","); // its own trace: nothing in it
  v->caller = copy_to(&v->rg, by->caller); v->bag = copy_to(&v->rg, bag.n ? bag : by->bag); v->meta = copy_to(&v->rg, metadata.n ? metadata : by->meta); v->depth = by->depth;
  if (by->held) { v->held = true; memcpy(v->fx, by->fx, 36); }
  if (trace.n == 32) { char *t = region_alloc(&v->rg, 55); memcpy(t, "00-", 3); memcpy(t + 3, trace.p, 32); t[35] = '-'; memcpy(t + 36, trace.p, 16); memcpy(t + 52, "-01", 3); v->trace = (Str){t, 55}; }
  else v->trace = copy_to(&v->rg, trace.n == 55 ? trace : by->trace);
  trace_begin(v);
}
// What is there in place of what is needed, as a reason.
bool bad_is(In *in, const char *from, const char *why) {
  if (in->at) return false;
  In v = {from, in->e, in->rg, NULL, 0}; Str is; Buf b = {0}; put_raw(&b, why, strlen(why));
  if (get_skip(&v, &is) && is.n) { int64_t n = is.n; if (n > 60) for (n = 60; (is.p[n] & 0xc0) == 0x80; n--); put_lit(&b, ", and this is "); put_raw(&b, is.p, (size_t)n); if (n < is.n) put_lit(&b, "…"); }
  put_c(&b, 0); in->why = (const char *)copy_to(in->rg, (Str){b.p, (int64_t)b.n}).p; free(b.p); in->at = true; return false;
}
// A field that the type does not have. `names`: the ones that it has, each with a zero behind it, and a zero at the end.
bool other_field(In *in, Str k, const char *names) {
  if (!in->strict || (k.n && *k.p == '_')) return true;
  if (in->at) return false;
  int n = 0, i = 0; for (const char *s = names; *s; s += strlen(s) + 1) n++;
  Buf b = {0}; put_lit(&b, "unknown field `"); put_raw(&b, k.p, (size_t)k.n); if (n) put_lit(&b, "`, expected "); else put_lit(&b, "`, there are no fields"); if (n > 2) put_lit(&b, "one of ");
  for (const char *s = names; *s; s += strlen(s) + 1, i++) { if (i && n == 2) put_lit(&b, " or "); else if (i) put_lit(&b, ", "); put_c(&b, '`'); put_raw(&b, s, strlen(s)); put_c(&b, '`'); }
  put_c(&b, 0); in->why = (const char *)copy_to(in->rg, (Str){b.p, (int64_t)b.n}).p; free(b.p); in->at = true; return false;
}
static void call_here(Fn *t, int32_t slot, Str data, Str trace) {
  Conn *was = on; Ctx *who = cur; use(t->conn);
  Invocation *v = invocation(t->f); v->given = t->given; v->slot = slot + 1; v->gen = slots[slot].gen; uuid_write(v->id, rnd(), rnd());
  v->data = copy_to(&v->rg, data); v->trace = copy_to(&v->rg, trace);
  if (t->conn->part->asks) {
    Invocation *by = slots[slot].inv; static Buf b; b.n = 0;
    put_lit(&b, "{\"worker_name\":"); put_str(&b, (Str){was->part->name, (int64_t)strlen(was->part->name)}); put_lit(&b, ",\"function_id\":\""); put_raw(&b, by->f->id, strlen(by->f->id)); put_lit(&b, "\",\"invocation_id\":\""); put_raw(&b, by->id, 36); put_lit(&b, "\"}");
    v->caller = copy_to(&v->rg, (Str){b.p, (int64_t)b.n});
  }
  v->depth = slots[slot].inv->depth;
  trace_begin(v);
  if (t->f->calls) wake(fiber_of(v, invoke_body, v)); else { Ctx c = {.rg = &v->rg, .inv = v}; invoke(&c); }
  use(was); cur = who;
}
// An event goes out only when somebody observes it, and nobody waits for it.
bool emit_heard(Str id, void **who) {
  if (test_run && parts[0]->program && sock < 0) return false; // a test of this worker alone
  if (test_run || helper) return true; // the one that keeps the connection knows, and so does the test
  Fn *f = *who; if (!f) *who = f = find(id); return f && f->observers;
}
// The next event is for one observer, `only`. One that is not there yet hears it as soon as it is.
static Str emit_for; static Seeker *emit_late;
void emit_only(Str only) { emit_for = only; }
size_t emit_begin(Ctx *c, Str id) {
  size_t at = frame_begin(); put_lit(&tx, "{\"type\":\"invokefunction\",\"action\":{\"type\":\"void\"},\"function_id\":\""); put_raw(&tx, id.p, (size_t)id.n); put_c(&tx, '"'); put_space(&tx, id, S(""));
  if (emit_for.n) {
    put_lit(&tx, ",\"metadata\":{\"for_observer\":"); size_t from = tx.n; put_str(&tx, emit_for); Str said = {tx.p + from, (int64_t)(tx.n - from)}; emit_for.n = 0; Fn *f = find(id);
    for (Seeker *s = f ? f->seekers : NULL; s; s = s->next) if (s->is == OB_JOINING && str_eq(s->id, said)) emit_late = s;
    put_c(&tx, '}');
  }
  who(c); put_lit(&tx, ",\"data\":");
  return at;
}
void emit_end(size_t at) { put_c(&tx, '}'); frame_end(at, 1); if (emit_late) { put_raw(&emit_late->later, tx.p + at, tx.n - at); tx.n = at; emit_late = NULL; } }

// ── more than one core
// A function that takes long and looks at nothing that only this process has runs in a helper: a copy of this process,
// made when the first call needs one. This process keeps the connection. It gives a helper the message as it came, and
// passes on what the helper says, frame by frame; the last number of an id says whose call an answer is for.
typedef struct { int fd; Buf in, out; size_t at; } Link;
typedef struct { Link *of; int load; } Helper;
typedef struct Waits { struct Waits *next; Fn *f; size_t n; char p[]; } Waits;
static Helper *helpers; static int helpers_n, helpers_most = -1; static Waits *queue, **queue_end = &queue; static Str raw;
enum { WORTH = 200000, WORTH_BUSY = 12000 }; // ns: a call that keeps everybody else waiting too long, and one that is worth it when others do wait
static void ran(Fn *t, int64_t ns) {
  if (helper) { size_t at = frame_begin(); put_raw(&tx, (const char *)&ns, 8); put_raw(&tx, (const char *)&t, sizeof t); frame_end(at, 3); return; }
  t->cost = t->cost ? t->cost + (ns - t->cost) / 8 : ns; // one call that was interrupted says little
}
static void chans_leave(void);
static void helper_begin(int me) {
  helper = me; helpers_most = 0; rnd_left = 0; id_secret = (rnd() & ~0xffffull) | (uint64_t)me; mask_state = rnd(); ticks = false; resting = NULL; resting_end = &resting;
  for (int i = 0; i < parts_n; i++) { Conn *k = &conns[i]; use(k); close(k->fd); k->tls = NULL; for (int h = 0; h < helpers_n; h++) close(helpers[h].of[i].fd); rx = (Buf){0}; whole = (Buf){0}; k->spans = k->logs = (Buf){0}; rx_at = tx_sent = 0; in_parts = false; tx = (Buf){0}; buf_need(&rx, 1 << 18); }
  chans_leave(); shown.n = 0; slots = NULL; slots_n = slots_cap = 0; slot_free = -1; oldest = newest = NULL; ready = NULL; ready_end = &ready; naps_n = 0; watches = NULL; used_bytes = 0; queue = NULL; queue_end = &queue; helpers_n = 0; cur = NULL; running = NULL; frame_open = false;
  for (uint32_t i = 0; i <= by_mask; i++) if (by_hash[i]) by_hash[i]->local = false; // who observes it, only the other process hears
}
static void loop(void);
static bool helper_new(void) {
  int (*s)[2] = calloc((size_t)parts_n, sizeof *s);
  for (int i = 0; i < parts_n; i++) if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, s[i])) { while (i--) { close(s[i][0]); close(s[i][1]); } free(s); helpers_most = helpers_n; return false; }
  Conn *was = on; show(); pid_t p = fork();
  if (p == 0) {
    helper_begin(helpers_n + 1);
    for (int i = 0; i < parts_n; i++) { close(s[i][0]); conns[i].fd = s[i][1]; conns[i].up = true; }
    loop(); _exit(0);
  }
  use(was);
  if (p < 0) { for (int i = 0; i < parts_n; i++) { close(s[i][0]); close(s[i][1]); } free(s); helpers_most = helpers_n; return false; }
  helpers = realloc(helpers, sizeof *helpers * (size_t)(helpers_n + 1)); Helper *h = &helpers[helpers_n++]; *h = (Helper){.of = calloc((size_t)parts_n, sizeof(Link))};
  for (int i = 0; i < parts_n; i++) { close(s[i][1]); h->of[i].fd = s[i][0]; fcntl(s[i][0], F_SETFL, O_NONBLOCK); }
  free(s); return true;
}
static void link_push(Link *l) {
  size_t i = 0; while (i < l->out.n) { ssize_t k = send(l->fd, l->out.p + i, l->out.n - i, MSG_NOSIGNAL); if (k <= 0) break; i += (size_t)k; }
  if (i) { memmove(l->out.p, l->out.p + i, l->out.n - i); l->out.n -= i; }
}
static void link_put(Link *l, const char *p, size_t n) {
  unsigned char h[10]; int k = 0; h[k++] = 0x81;
  if (n < 126) h[k++] = (unsigned char)n; else if (n < 65536) { h[k++] = 126; h[k++] = (unsigned char)(n >> 8); h[k++] = (unsigned char)n; } else { h[k++] = 127; for (int i = 7; i >= 0; i--) h[k++] = (unsigned char)((uint64_t)n >> (8 * i)); }
  bool first = !l->out.n; put_raw(&l->out, (char *)h, (size_t)k); put_raw(&l->out, p, n); if (first) link_push(l);
}
static bool give(Fn *t, const char *p, size_t n) {
  // As many as are done within a millisecond wait at a helper, so that it never stands still; the others go to the one that is free first.
  int deep_ = t->f->calls ? 64 : t->cost > 500000 ? 1 : (int)(1000000 / (t->cost + 1)); if (deep_ > 16 && !t->f->calls) deep_ = 16;
  Helper *best = NULL; for (int i = 0; i < helpers_n; i++) if (!best || helpers[i].load < best->load) best = &helpers[i];
  if ((!best || best->load) && helpers_n < helpers_most && helper_new()) best = &helpers[helpers_n - 1];
  if (!best || best->load >= deep_) return false;
  best->load++; link_put(&best->of[t->conn - conns], p, n); return true;
}
static bool elsewhere(Fn *t) {
  if (helpers_most <= 0 || !t->f->free || t->cost < WORTH_BUSY) return false;
  if (t->cost < WORTH && rx_at == rx.n && !queue) return false;
  if (!queue && give(t, raw.p, (size_t)raw.n)) return true;
  if (!helpers_n) return false;
  Waits *w = malloc(sizeof *w + (size_t)raw.n); *w = (Waits){.f = t, .n = (size_t)raw.n}; memcpy(w->p, raw.p, (size_t)raw.n); *queue_end = w; queue_end = &w->next; return true;
}
static bool helpers_read(void) {
  bool any = false;
  for (int h = 0; h < helpers_n; h++) for (int i = 0; i < parts_n; i++) {
    Link *l = &helpers[h].of[i]; if (l->out.n) link_push(l);
    buf_need(&l->in, 65536); ssize_t g = recv(l->fd, l->in.p + l->in.n, l->in.cap - l->in.n, MSG_DONTWAIT);
    if (g == 0 || (g < 0 && errno != EAGAIN && errno != EINTR)) { if (!stop) fprintf(stderr, "a helper process ended; the worker ends too\n"); exit(1); } // as when all was in one process
    if (g < 0) continue;
    any = true; l->in.n += (size_t)g; size_t at = 0; use(&conns[i]);
    for (;;) {
      size_t have = l->in.n - at; unsigned char *b = (unsigned char *)l->in.p + at; if (have < 2) break;
      uint64_t n = b[1] & 127; size_t k = 2; if (n == 126) { if (have < 4) break; n = (uint64_t)b[2] << 8 | b[3]; k = 4; } else if (n == 127) { if (have < 10) break; n = 0; for (int j = 0; j < 8; j++) n = n << 8 | b[2 + j]; k = 10; }
      k += 4; if (have < k + n) { buf_need(&l->in, k + n - have); break; }
      if ((b[0] & 15) == 3) { unsigned char v[16]; for (size_t j = 0; j < 16; j++) v[j] = b[k + j] ^ b[k - 4 + (j & 3)]; int64_t ns; Fn *t; memcpy(&ns, v, 8); memcpy(&t, v + 8, sizeof t); helpers[h].load--; ran(t, ns); }
      else if (on->up) put_raw(&tx, (char *)b, k + n);
      at += k + n;
    }
    if (at == l->in.n) l->in.n = 0; else if (at) { memmove(l->in.p, l->in.p + at, l->in.n - at); l->in.n -= at; }
  }
  while (queue && give(queue->f, queue->p, queue->n)) { Waits *w = queue; queue = w->next; if (!queue) queue_end = &queue; free(w); any = true; }
  return any;
}
static struct { Str caller, meta, fx, pub, bag, act; int64_t depth; } sent; // with the call that is read now
static bool over; // the worker has done the last thing before it ends, such as writing its data to the disk
static void called(Str id, Str fid, Str data, Str trace) {
  Fn *t = find(fid); const Function *f = t ? t->f : NULL;
  bool other = f && !helper && sent.pub.n && (sent.pub.n != 36 || memcmp(sent.pub.p, t->pub, 36)); // the engine decided on a function that is not this one any more
  if (f && !other && f->free && !sent.fx.n && elsewhere(t)) return;
  static uint32_t looks; bool timed = f && (helper || (helpers_most > 0 && f->free && (t->cost > 5000 || !(looks++ & 7))));
  if (!f && watches && watch_called(id, fid, data)) return;
  static const Function nobody = {.id = "unknown"};
  Invocation *v = invocation(f ? f : &nobody); if (f) v->given = t->given;
  v->answers = id.n == 36; if (v->answers) memcpy(v->id, id.p, 36); else uuid_write(v->id, rnd(), rnd());
  if (!f) { Ctx c = {.rg = &v->rg, .inv = v}; size_t at = answer_head(v); put_failure(&tx, S("function_not_found"), S("this worker has no such function")); finish(&c, at, 0); return; }
  if (over) { Ctx c = {.rg = &v->rg, .inv = v}; size_t at = answer_head(v); put_failure(&tx, S("worker_stopping"), S("this worker ends, and did not begin the call")); finish(&c, at, 0); return; }
  if (other) { Ctx c = {.rg = &v->rg, .inv = v}; size_t at = answer_head(v); put_failure(&tx, S("FX_DENIED"), S("Function publication mismatch")); finish(&c, at, 0); return; }
  if (sent.fx.n == 36) { v->held = true; memcpy(v->fx, sent.fx.p, 36); }
  v->depth = sent.depth; v->caller = sent.caller; v->meta = sent.meta; v->bag = sent.bag; v->act = sent.act;
  if (f->calls || f->loops) { v->caller = copy_to(&v->rg, v->caller); v->bag = copy_to(&v->rg, v->bag); v->act = copy_to(&v->rg, v->act); v->meta = copy_to(&v->rg, v->meta); v->data = copy_to(&v->rg, data); v->trace = copy_to(&v->rg, trace); trace_begin(v); Fiber *b = fiber_of(v, invoke_body, v); if (timed) { v->timed = t; b->timed = true; b->ns = 0; } if (f->calls) wake(b); else go(b); }
  else { v->data = data; v->trace = trace; trace_begin(v); if (timed) { v->timed = t; slice_at = mono(); } Ctx c = {.rg = &v->rg, .inv = v}; turn++; ticking(); looked_in = half = false; invoke(&c); } // it never waits: no stack, no copy
}

static void offer(const char *name), life(const Function *f);
static void hello(void) {
  size_t at = frame_begin();
  put_lit(&tx, "{\"type\":\"invokefunction\",\"function_id\":\"engine::workers::register\",\"action\":{\"type\":\"void\"},\"data\":{\"runtime\":\"iii\",\"version\":\"0.29.0\",\"name\":");
  const char *name = parts_n == 1 ? getenv("III_WORKER_NAME") : NULL; if (!name || !*name) name = on->part->name;
  put_str(&tx, (Str){name, (int64_t)strlen(name)});
  put_lit(&tx, ",\"os\":\"" OS "\",\"pid\":"); put_int(&tx, getpid());
  const char *space = getenv("III_NAMESPACE"); if (space && *space) { put_lit(&tx, ",\"namespace\":"); put_str(&tx, (Str){space, (int64_t)strlen(space)}); }
  const char *alone = getenv("III_ISOLATION"); if (alone && *alone) { put_lit(&tx, ",\"isolation\":"); put_str(&tx, (Str){alone, (int64_t)strlen(alone)}); }
  // What this worker may touch. The engine refuses every call beyond it.
  const char *may = getenv("III_FX");
  if (may && *may) {
    Region rg = {0}; In in = {.p = may, .e = may + strlen(may), .rg = &rg}; Str all; ws(&in);
    if (*in.p != '{' || !get_skip(&in, &all) || (ws(&in), in.p != in.e)) { fprintf(stderr, "III_FX is not a JSON object: %s\n", may); exit(1); }
    put_lit(&tx, ",\"fx\":"); put_raw(&tx, all.p, (size_t)all.n); limited = part_of(all, "allowed_effects").n > 0;
  }
  put_lit(&tx, ",\"features\":["); bool events = false; for (int i = 0; i < on->part->functions_n; i++) events |= on->part->functions[i].event;
  // Who called comes with a call only to who asks for it. Every worker that calls others passes on how deep it is.
  bool asks = on->part->asks; for (int i = 0; i < on->part->functions_n; i++) asks |= on->part->functions[i].calls;
  if (asks && parts_n == 1 && !events) put_lit(&tx, "\"observe.v1\",");
  if (parts_n > 1 || events) put_lit(&tx, "\"observe.v1\",\"observe.v2\",\"local-dispatch.v1\","); put_lit(&tx, "\"observe.capture\",\"large-messages.v1\",\"fx.publication.v1\",\"fx.context.v1\"]}}"); frame_end(at, 1);
  if (on->part->start && !test_run && on->begun < 2) { if (!on->begun) { on->begun = 1; life(on->part->start); } return; }
  offer(name);
}
// It can run for as long as the worker does, so what it reads from a resource is a copy.
static void life(const Function *f) { Invocation *v = invocation(f); v->copies = true; uuid_write(v->id, rnd(), rnd()); wake(fiber_of(v, invoke_body, v)); }
// A worker that can not start ends, and whoever runs it starts it again.
static void life_end(Ctx *c) {
  Invocation *v = c->inv; const Part *w = v->conn->part; if (v->stays || (v->f != w->start && v->f != w->stop)) return;
  if (c->fail_code.n || c->err) {
    if (c->fail_code.n) fprintf(stderr, "%s failed: %.*s: %.*s\n", v->f->id, (int)c->fail_code.n, c->fail_code.p, (int)c->fail_msg.n, c->fail_msg.p);
    else threw(c, w, v->f->id);
    if (v->f == w->start) { use(v->conn); trace_tell(true); flush(); exit(1); }
  } else if (v->f == w->start) { Conn *was = on; use(v->conn); on->begun = 2; const char *name = parts_n == 1 ? getenv("III_WORKER_NAME") : NULL; offer(name && *name ? name : w->name); use(was); }
}
// What `start` starts and does not wait for runs as long as the worker does.
static bool life_goes_on(Ctx *c) {
  Invocation *v = c->inv; if (v->answers || !v->conn || v->f != v->conn->part->start || c->fail_code.n || c->err) return false;
  const Part *w = v->conn->part; life_end(c); v->stays = true;
  for (Task *t = v->tasks; t; t = t->next) task_begin(t);
  for (Task *t; (t = v->tasks);) {
    task_wait(c, t); v->tasks = t->next; if (t->joined) continue;
    if (t->failed) fprintf(stderr, "what %s started failed: %.*s: %.*s\n", v->f->id, (int)t->code.n, t->code.p, (int)t->msg.n, t->msg.p);
    else if (t->err) { c->err = t->err; c->errv = t->errv; threw(c, w, "what start started"); c->err = 0; }
  }
  return true;
}
static bool calls_run(void) { for (Invocation *v = newest; v; v = v->prev) if (!v->stays) return true; return false; }
// `import { .. } from w in env "NAME", "default"`: the namespace of an observer that the environment says.
static char *spaced(const char *m) {
  static const char mark[] = "\"\\u0001"; Buf b = {0};
  for (const char *at; (at = strstr(m, mark));) {
    const char *name = at + sizeof mark - 1, *mid = strstr(name, "\\u0001"), *end = mid ? strchr(mid, '"') : NULL; if (!end) break;
    char var[256]; snprintf(var, sizeof var, "%.*s", (int)(mid - name), name); const char *v = getenv(var), *own = getenv("III_NAMESPACE");
    put_raw(&b, m, (size_t)(at - m)); size_t from = b.n;
    if (v && *v) put_str(&b, (Str){v, (int64_t)strlen(v)}); else if (end > mid + 6) { put_c(&b, '"'); put_raw(&b, mid + 6, (size_t)(end - mid - 6)); put_c(&b, '"'); }
    else { if (!own || !*own) own = "default"; put_str(&b, (Str){own, (int64_t)strlen(own)}); }
    for (size_t i = from; v && *v && i < b.n; i++) if (b.p[i] == '%') { put_c(&b, 0); memmove(b.p + i + 1, b.p + i, b.n - i - 1); i++; } // it is a format
    m = end + 1;
  }
  put_raw(&b, m, strlen(m) + 1); return b.p;
}
// What it does, for everybody.
static void offer(const char *name) {
  const Part *w = on->part; const char *space = getenv("III_NAMESPACE");
  // Events last: who hears that one is there calls the rest of this worker at once.
  for (int n = 0; n < 2 * w->functions_n; n++) {
    const Function *f = &w->functions[n % w->functions_n]; if (f->event != (n >= w->functions_n)) continue; Fn *t = find((Str){f->id, (int64_t)strlen(f->id)});
    // Its own id at each connection: the engine sends it along when it let a limited call through to this very function.
    uuid_write(t->pub, rnd(), rnd());
    size_t at = frame_begin(); put_raw(&tx, f->registration, strlen(f->registration) - 1); put_lit(&tx, ",\"publication_id\":\""); put_raw(&tx, t->pub, 36); put_lit(&tx, "\"}"); frame_end(at, 1);
  }
  for (int i = 0; i < w->observers_n; i++) {
    // The same one each time, so that a worker that comes back takes over what waited for it.
    char id[37] = {0}, *m; if (asprintf(&m, "%s %s %d %s", name, space ? space : "", i, w->observers[i].message) < 0) abort();
    char *msg = spaced(w->observers[i].message); free(m); if (asprintf(&m, "%s %s %d %s", name, space ? space : "", i, msg) < 0) abort();
    Str all = {m, (int64_t)strlen(m)}; uint64_t a = hash(all); m[0] ^= 1; uuid_write(id, a, hash(all)); free(m);
    if (asprintf(&m, msg, id) < 0) abort();
    send_text(m, strlen(m)); free(m); free(msg);
  }
  for (Watch *x = watches; x; x = x->next) if (x->conn == on && !x->over) watch_say(x);
  for (Fn *t = offers; t; t = t->more) if (t->conn == on) offer_say(t);
  for (Ob *o = obs; o; o = o->next) if (o->conn == on && !o->said) ob_say(o);
  fprintf(stderr, "%s: %d functions, %d observers\n", name, w->functions_n, w->observers_n);
}
// A test that calls other workers: `iiic test` is the engine, and gives each worker one message at a time. The answer
// to its ping says that the worker is done with what it could do, and what time it is there.
static int test_ping; static int64_t test_hold; // until when the test may wait to hear whether something came from outside
static void test_body(Fiber *f) {
  static Function me = {.id = "test"}; static Invocation v; static void *land[LAND]; Ctx *c = &f->ctx;
  v.f = &me; uuid_write(v.id, rnd(), rnd()); joins(&v);
  *c = (Ctx){.rg = &v.rg, .inv = &v, .fiber = f, .catch = land}; cur = c;
  if (MARK(land)) { show(); fprintf(stderr, "%.*s: %.*s\n", (int)c->fail_code.n, c->fail_code.p, (int)c->fail_msg.n, c->fail_msg.p); draws_show(); exit(1); }
  parts[0]->program(c); show();
  if (c->err) { threw(c, parts[0], "the test"); draws_show(); exit(1); }
  exit(0);
}
// What the engine says about the functions of this program: who observes them, and whether calls can stay here.
static void hook_run(const Function *f, Fn *e, Seeker *s) { // `s` is what it belongs to, or NULL when nobody waits for it
  (void)e; static Buf b; b.n = 0; put_lit(&b, "{\"id\":"); put_raw(&b, s->id.p, (size_t)s->id.n); put_lit(&b, ",\"to\":"); if (s->to.n) put_raw(&b, s->to.p, (size_t)s->to.n); else put_lit(&b, "\"\""); put_lit(&b, ",\"asked\":"); if (s->args.n) put_raw(&b, s->args.p, (size_t)s->args.n); else put_lit(&b, "{}");
  put_lit(&b, ",\"when\":"); if (s->when.n) put_raw(&b, s->when.p, (size_t)s->when.n); else put_lit(&b, "{}"); put_c(&b, '}');
  Invocation *v = own_run(f, (Str){b.p, (int64_t)b.n}); if (s->is == OB_JOINING) v->seeker = s;
}
static void seeker_free(Seeker *s) { free(s->ack.p); free(s->later.p); free(s); }
// It is not there any more. One that is still joining is let go when that is over.
static void seeker_gone(Fn *f, Seeker *s) {
  if (s->is == OB_JOINING) { s->is = OB_GONE; s->next = NULL; return; }
  if (f->f->leaves) hook_run(f->f->leaves, f, s);
  seeker_free(s);
}
static void seeker_drop(Fn *f, Str id) { for (Seeker **p = &f->seekers, *s; (s = *p);) if (str_eq(s->id, id)) { *p = s->next; seeker_gone(f, s); } else p = &s->next; }
bool observe_any(Ctx *c, Str id, int l) { (void)c; (void)l; if (test_run && sock < 0) return false; Fn *f = find(id); return f && f->observers > 0; }
bool observe_reject(Ctx *c, Str id, Str code, Str why, int l) {
  (void)l; for (uint32_t i = 0; i <= by_mask; i++) for (Seeker **p = by_hash[i] ? &by_hash[i]->seekers : NULL, *s; p && (s = *p); p = &s->next) {
    Fn *f = by_hash[i]; Str own; In in = {s->id.p, s->id.p + s->id.n, c->rg, NULL, 0}; if (!get_str(&in, &own) || !str_eq(own, id)) continue;
    if (s->is != OB_THERE) return false;
    Conn *was = on; use(f->conn); if (on->up) { size_t at = frame_begin(); put_raw(&tx, s->ack.p, s->ack.n); put_failure(&tx, code, why); put_c(&tx, '}'); frame_end(at, 1); } use(was);
    *p = s->next; if (f->observers) f->observers--; if (f->f->leaves) hook_run(f->f->leaves, f, s); seeker_free(s); return true;
  }
  return false;
}
static void seeker_ack(Seeker *s, Ctx *c, bool failed) {
  size_t at = frame_begin(); put_raw(&tx, s->ack.p, s->ack.n);
  if (c && failed) put_failure(&tx, c->fail_code, c->fail_msg); else if (c && c->err) c->inv->conn->part->write_error(c, &tx);
  put_c(&tx, '}'); frame_end(at, 1);
  if (s->later.n) { put_raw(&tx, s->later.p, s->later.n); s->later.n = 0; }
}
// Gives whether the engine can hear now that this one is there.
static void seeker_add(Fn *f, Str m, Str o) {
  Str id = part_of(o, "id"), args = part_of(o, "args"), to = part_of(o, "target"), when = part_of(o, "filters"); if (!id.n) return;
  if (str_eq(args, S("null"))) args.n = 0;
  static Seeker plain; bool new = false, keep = f->f->seek || f->f->joins || f->f->leaves;
  Seeker *s = keep ? f->seekers : &plain; if (!keep) goto ack; while (s && !str_eq(s->id, id)) s = s->next;
  if (s && !(str_eq(s->args, args) && str_eq(s->to, to) && str_eq(s->when, when))) { seeker_drop(f, id); s = NULL; }
  new = !s;
  if (new) {
    s = calloc(1, sizeof *s + (size_t)(id.n + args.n + to.n + when.n)); char *p = (char *)(s + 1);
    Str from[] = {id, args, to, when}, *into[] = {&s->id, &s->args, &s->to, &s->when};
    for (int i = 0; i < 4; i++) { if (from[i].n) memcpy(p, from[i].p, (size_t)from[i].n); *into[i] = (Str){p, from[i].n}; p += from[i].n; }
    Seeker **end = &f->seekers; while (*end) end = &(*end)->next; *end = s;
  }
  s->seen = true; ack:; Buf *b = &s->ack; b->n = 0; put_lit(b, "{\"type\":\"observerack\"");
  static const char *const keys[] = {"function_id", "namespace", "revision"}; Str fid = part_of(m, "function_id"); if (!fid.n) fid = part_of(m, "id");
  for (int i = 0; i < 3; i++) { Str v = i ? part_of(m, keys[i]) : fid; if (!v.n) continue; put_lit(b, ",\""); put_raw(b, keys[i], strlen(keys[i])); put_lit(b, "\":"); put_raw(b, v.p, (size_t)v.n); }
  put_lit(b, ",\"id\":"); put_raw(b, id.p, (size_t)id.n);
  if (new && f->f->joins) { s->is = OB_JOINING; hook_run(f->f->joins, f, s); } else if (s->is == OB_THERE) seeker_ack(s, NULL, false);
}
// The end of what the program started by itself.
static void own_end(Ctx *c, bool failed) {
  Invocation *v = c->inv; Seeker *s = v->seeker; Conn *was = on; use(v->conn);
  if (s) {
    bool gone = s->is == OB_GONE, bad = failed || c->err; Fn *f = NULL;
    for (int i = 0; i < on->part->functions_n && !f; i++) if (on->part->functions[i].joins == v->f) f = find((Str){on->part->functions[i].id, (int64_t)strlen(on->part->functions[i].id)});
    s->is = OB_THERE;
    if (!gone && on->up) seeker_ack(s, c, failed);
    if (bad) { for (Seeker **p = &f->seekers; *p; p = &(*p)->next) if (*p == s) { *p = s->next; if (f->observers) f->observers--; break; } seeker_free(s); }
    else if (gone) seeker_gone(f, s);
  } else if (failed) { if (c->fail_code.p != cut_off) fprintf(stderr, "%s failed: %.*s: %.*s\n", v->f->id, (int)c->fail_code.n, c->fail_code.p, (int)c->fail_msg.n, c->fail_msg.p); }
  else if (c->err) threw(c, v->conn->part, v->f->id);
  use(was); v->answered = true; finish(c, 0, 0);
}
static void observed(Str type, Str m) {
  bool all = str_eq(type, S("functionregistered")); Fn *f = find(inside(part_of(m, all ? "id" : "function_id"))); if (!f) return;
  if (all) {
    f->observers = 0; for (Seeker *s = f->seekers; s; s = s->next) s->seen = false;
    f->local = str_eq(part_of(m, "local_dispatch"), S("true")); Str l = part_of(m, "observers"), o;
    static Region none; In in = {l.p, l.p + l.n, &none, NULL, 0};
    if (l.n && take(&in, '[') && !take(&in, ']')) do { if (!get_skip(&in, &o)) break; f->observers++; seeker_add(f, m, o); } while (take(&in, ','));
    for (Seeker **p = &f->seekers, *s; (s = *p);) if (!s->seen) { *p = s->next; seeker_gone(f, s); } else p = &s->next;
  } else if (str_eq(type, S("observeradded"))) { f->observers++; seeker_add(f, m, part_of(m, "observer")); } else if (f->observers) { f->observers--; seeker_drop(f, part_of(m, "id")); }
  if (all || f->observers) f->local = f->local && !f->observers; else f->local = true;
}
static void message(const char *p, size_t n) {
  Region none = {0}; In in = {p, p + n, &none, NULL, 0};
  Str key, type = {0}, id = {0}, fid = {0}, data = {0}, result = {0}, error = {0}, trace = {0}, *to;
  if (!take(&in, '{')) return;
  raw = (Str){p, (int64_t)n}; sent.caller = sent.meta = sent.fx = sent.pub = sent.bag = sent.act = (Str){0}; sent.depth = 0;
  do {
    if (!get_str(&in, &key) || !take(&in, ':')) break;
    if (str_eq(key, S("type"))) { if (!get_str(&in, &type)) break; continue; }
    to = NULL;
    switch (key.n) {
      case 13: if (str_eq(key, S("invocation_id"))) to = &id; else if (str_eq(key, S("observe_depth"))) { if (!get_int(&in, &sent.depth)) return; continue; } break;
      case 8: if (str_eq(key, S("metadata"))) to = &sent.meta; break;
      case 10: if (str_eq(key, S("fx_context"))) to = &sent.fx; else if (str_eq(key, S("activation"))) to = &sent.act; break;
      case 14: if (str_eq(key, S("publication_id"))) to = &sent.pub; break;
      case 11: if (str_eq(key, S("function_id"))) to = &fid; else if (str_eq(key, S("traceparent"))) to = &trace; break;
      case 7: if (str_eq(key, S("baggage"))) to = &sent.bag; break;
      case 4: if (str_eq(key, S("data"))) to = &data; break;
      case 6: if (str_eq(key, S("result"))) to = &result; else if (str_eq(key, S("caller"))) to = &sent.caller; break;
      case 5: if (str_eq(key, S("error"))) to = &error; break;
    }
    if (to == &id || to == &fid || to == &trace || to == &sent.fx || to == &sent.pub || to == &sent.bag) { Str s; if (get_null(&in)) continue; if (!get_str(&in, &s)) break; *to = s; }
    else if (!get_skip(&in, to)) break;
  } while (take(&in, ','));
  if (str_eq(type, S("invokefunction"))) called(id, fid, data, trace);
  else if (str_eq(type, S("invocationresult"))) { int h = helpers_n && id.n == 36 ? hex4(id.p + 32) : 0; if (h > 0 && h <= helpers_n) link_put(&helpers[h - 1].of[on - conns], p, n); else answered(id, result, error); }
  else if (test_run && type.n > 6 && !memcmp(type.p, "stream", 6)) chan_told(type, id, data, error);
  else if (str_eq(type, S("workerregistered"))) hello();
  else if (str_eq(type, S("functionregistered")) || str_eq(type, S("observeradded")) || str_eq(type, S("observerremoved"))) observed(type, (Str){p, (int64_t)n});
  else if (test_run && parts[0]->program && str_eq(type, S("test"))) wake(fiber(test_body, NULL));
  else if (str_eq(type, S("ping"))) send_text("{\"type\":\"pong\"}", 15);
  else if (obs && (str_eq(type, S("observeresult")) || str_eq(type, S("observerstatechanged"))) && ob_told((Str){p, (int64_t)n}, type.n == 13, error)) {}
  else if (watches && str_eq(type, S("observeresult"))) watch_answer(part_of((Str){p, (int64_t)n}, "id"), error);
  else if (str_eq(type, S("registrationrejected")) || (str_eq(type, S("observeresult")) && error.n)) {
    // What an observer may not do is no secret of a log line full of JSON.
    Str code = inside_of(error, "code"), msg = inside_of(error, "message");
    fprintf(stderr, "the engine refused %s: %.*s: %.*s\n", str_eq(type, S("observeresult")) ? "an observer" : "a function", (int)code.n, code.p, (int)msg.n, msg.p);
  }
  region_drop(&none);
}
static int64_t real_ms(void);
// gives false when the connection is over
static bool take_frames(void) {
  if (on->asks) {
    char *end = memmem(rx.p, rx.n, "\r\n\r\n", 4);
    if (!end) return rx.n < (1 << 16) && real_ms() - on->since < 10000;
    if (memcmp(rx.p, "HTTP/1.1 101", 12)) return false;
    rx_at = (size_t)(end + 4 - rx.p); tx_sent = on->asks; on->asks = 0;
  }
  for (;;) {
    size_t have = rx.n - rx_at; unsigned char *b = (unsigned char *)rx.p + rx_at;
    if (have < 2) break;
    uint64_t n = b[1] & 127; size_t h = 2;
    if (n == 126) { if (have < 4) break; n = (uint64_t)b[2] << 8 | b[3]; h = 4; }
    else if (n == 127) { if (have < 10) break; n = 0; for (int i = 0; i < 8; i++) n = n << 8 | b[2 + i]; h = 10; }
    if (n > (64u << 20) + 4096 || (b[1] & 128)) return false;
    if (have < h + n) { buf_need(&rx, h + n - have); break; }
    int op = b[0] & 15; bool fin = b[0] & 128; if (!op && whole.n + n > (64u << 20) + 4096) return false; char *body = (char *)b + h;
    rx_at += h + n;
    if (op == 9 && test_run && n && *body == 'w') { test_hold = real_ms() + 20; waits_woke = false; }
    else if (op == 9 && test_run) { int64_t t = 0; for (size_t i = 0; i < n; i++) t = t * 10 + (body[i] - '0'); if (t > test_ms) test_ms = t; test_ping++; }
    else if (op == 9) { size_t at = frame_begin(); put_raw(&tx, body, n); frame_end(at, 10); }
    else if (op == 8) { if (on->chan) chan_over(on->chan, n < 2 ? 1000 : (int)((unsigned char)body[0] << 8 | (unsigned char)body[1]), body + 2, n < 2 ? 0 : n - 2); return false; }
    else if (op == 1 || op == 2 || op == 0) {
      if (on->chan) { if (fin && !in_parts) chan_heard(on->chan, body, n, op == 2); else { if (op) whole.n = 0, on->raw_parts = op == 2; put_raw(&whole, body, n); in_parts = !fin; if (fin) chan_heard(on->chan, whole.p, whole.n, on->raw_parts); } }
      else if (fin && !in_parts) message(body, n);
      else { if (op) whole.n = 0; put_raw(&whole, body, n); in_parts = !fin; if (fin) message(whole.p, whole.n); }
    }
  }
  if (rx_at == rx.n) rx.n = rx_at = 0;
  else if (rx_at > rx.cap / 2) { memmove(rx.p, rx.p + rx_at, rx.n - rx_at); rx.n -= rx_at; rx_at = 0; }
  return true;
}
static size_t url_skip(const char *url) { return !strncmp(url, "wss://", 6) ? 6 : !strncmp(url, "ws://", 5) ? 5 : 0; }
static void patience(int s) { struct timeval t = {s, 0}; setsockopt(sock, SOL_SOCKET, SO_RCVTIMEO, &t, sizeof t); setsockopt(sock, SOL_SOCKET, SO_SNDTIMEO, &t, sizeof t); }
static struct sockaddr_storage engine_at; static socklen_t engine_at_n;
// `later`: the socket of a stream. Nobody waits for it: what it asks (`asks` bytes) goes out first, and the rest when the
// engine has said yes, which `take_frames` sees.
static bool dial(const char *url, bool later) {
  bool safe = !strncmp(url, "wss://", 6); char host[256], port[8]; strcpy(port, safe ? "443" : "49134"); const char *p = url + url_skip(url); bool six = *p == '['; size_t k = six ? strcspn(++p, "]") : strcspn(p, ":/");
  if (k >= sizeof host) return false;
  memcpy(host, p, k); host[k] = 0; p += k; if (six && *p) p++;
  if (*p == ':') { p++; size_t m = strcspn(p, "/"); if (m < sizeof port) { memcpy(port, p, m); port[m] = 0; } p += m; }
  if (safe || !engine_at_n) later = false;
  if (later) {
    sock = socket(engine_at.ss_family, SOCK_STREAM | SOCK_CLOEXEC, 0); if (sock < 0) return false;
    fcntl(sock, F_SETFL, fcntl(sock, F_GETFL) | O_NONBLOCK);
    if (connect(sock, (struct sockaddr *)&engine_at, engine_at_n) && errno != EINPROGRESS) { close(sock); sock = -1; return false; }
  } else {
  struct addrinfo want = {.ai_socktype = SOCK_STREAM}, *list; if (getaddrinfo(host, port, &want, &list)) return false;
  sock = -1;
  for (struct addrinfo *a = list; a; a = a->ai_next) { sock = socket(a->ai_family, a->ai_socktype | SOCK_CLOEXEC, 0); if (sock < 0) continue; if (!connect(sock, a->ai_addr, a->ai_addrlen)) { if (a->ai_addrlen <= sizeof engine_at) memcpy(&engine_at, a->ai_addr, engine_at_n = a->ai_addrlen); break; } close(sock); sock = -1; }
  freeaddrinfo(list); if (sock < 0) return false;
  }
  int one = 1; setsockopt(sock, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one); if (!later) patience(10);
  if (safe && !tls_begin(host)) { line_close(); return false; }
  static const char B[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"; char key[25]; uint64_t r = rnd(), q = rnd();
  for (int i = 0; i < 21; i++) { key[i] = B[(i < 10 ? r : q) >> (6 * (i % 10)) & 63]; } key[21] = 'A'; key[22] = key[23] = '='; key[24] = 0;
  char t[1024]; const char *token = getenv("III_TOKEN"); int n = snprintf(t, sizeof t, "GET %s HTTP/1.1\r\nHost: %s:%s\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: %s\r\nSec-WebSocket-Version: 13\r\n%s%s%s\r\n", *p ? p : "/", host, port, key, token ? "Authorization: Bearer " : "", token ? token : "", token ? "\r\n" : "");
  if (n >= (int)sizeof t || (!later && net_send(t, (size_t)n, 0) != n)) { line_close(); return false; }
  rx.n = rx_at = tx.n = tx_sent = 0; in_parts = false; buf_need(&rx, 1 << 18);
  if (later) { put_raw(&tx, t, (size_t)n); on->asks = (size_t)n; on->since = real_ms(); return true; }
  for (;;) {
    ssize_t g = net_recv(rx.p + rx.n, rx.cap - rx.n, 0); if (g <= 0) { line_close(); return false; }
    rx.n += (size_t)g; char *end = memmem(rx.p, rx.n, "\r\n\r\n", 4);
    if (!end && rx.n == rx.cap) { line_close(); return false; } // no answer to a handshake is that long
    if (end) { bool ok = !memcmp(rx.p, "HTTP/1.1 101", 12); rx_at = (size_t)(end + 4 - rx.p); if (!ok) { fprintf(stderr, "the engine refused the connection\n"); line_close(); } else { patience(0); if (safe) fcntl(sock, F_SETFL, fcntl(sock, F_GETFL) | O_NONBLOCK); } return ok; }
  }
}
// The socket of one end of a stream. In a test the engine of the test carries the elements, as messages with an order.
// `came`: its socket has something, as the last look at all of them told.
struct Chan { Chan *next; Conn conn; Stream *s; bool writer, over, closing, paused, came; };
static Chan *chans; static size_t chans_n;
static void chans_leave(void) { for (Chan *k = chans; k; k = k->next) if (k->conn.fd >= 0) close(k->conn.fd); chans = NULL; chans_n = 0; }
static void test_say(Stream *s, const char *type, const char *key, const char *p, size_t n) {
  size_t at = frame_begin(); put_lit(&tx, "{\"type\":\""); put_raw(&tx, type, strlen(type)); put_lit(&tx, "\",\"invocation_id\":\""); put_raw(&tx, s->id, strlen(s->id)); put_c(&tx, '"');
  if (n) { put_c(&tx, ','); put_c(&tx, '"'); put_raw(&tx, key, strlen(key)); put_lit(&tx, "\":"); put_raw(&tx, p, n); }
  put_c(&tx, '}'); frame_end(at, 1);
}
static bool chan_open(Stream *s, bool writer) {
  Chan *k = calloc(1, sizeof *k); k->s = s; k->writer = writer; k->conn = (Conn){.part = on->part, .chan = k, .fd = -1};
  if (!test_run) {
    const char *url = getenv("III_URL"); if (!url || !*url) url = "ws://127.0.0.1:49134";
    size_t skip = url_skip(url); char at[512]; snprintf(at, sizeof at, "%.*s/ws/channels/%s?key=%s&dir=%s", (int)(skip + strcspn(url + skip, "/")), url, s->id, s->key, writer ? "write" : "read");
    Conn *was = on; use(&k->conn); bool ok = dial(at, true); if (!ok) { free(rx.p); free(tx.p); tx = (Buf){0}; } use(was);
    if (!ok) { free(k); return false; }
  }
  k->next = chans; chans = k; chans_n++; s->chan = k; return true;
}
static void chan_send(Stream *s, const char *p, size_t n, bool raw) {
  if (test_run) { s->credit--; test_say(s, "streamitem", "data", p, n - (p[n - 1] == '\n')); return; }
  Conn *was = on; use(&s->chan->conn); size_t at = frame_begin(); put_raw(&tx, p, n); frame_end(at, raw ? 2 : 1); use(was);
}
static bool chan_full(Stream *s) { return test_run ? s->credit < 1 : s->chan && s->chan->conn.tx.n > PENDING; }
static void chan_more(Stream *s) { if (test_run && !s->credit) { s->credit = 1; test_say(s, "streamread", NULL, NULL, 0); } }
static void chan_end(Stream *s, bool failed) {
  Chan *k = s->chan; s->chan = NULL; k->s = NULL; k->closing = true;
  if (k->over) return;
  static Buf e; e.n = 0;
  if (test_run) {
    if (failed) { put_lit(&e, "{\"code\":"); put_str(&e, s->code); put_lit(&e, ",\"message\":"); put_str(&e, s->msg); put_c(&e, '}'); }
    test_say(s, k->writer ? "streamend" : "streamclose", "error", e.p, e.n); k->over = true; return;
  }
  if (failed) { put_c(&e, 4000 >> 8); put_c(&e, (char)(4000 & 255)); put_raw(&e, s->code.p, (size_t)(s->code.n > 120 ? 120 : s->code.n)); }
  Conn *was = on; use(&k->conn); size_t at = frame_begin(); put_raw(&tx, e.p, e.n); frame_end(at, 8); use(was);
}
static void chan_heard(Chan *k, const char *p, size_t n, bool raw) { if (k->s && !k->writer && n) item_add(k->s, p, n, raw); }
static void chan_over(Chan *k, int code, const char *why, size_t n) {
  if (k->over) return;
  k->over = true; Stream *s = k->s; if (!s) return;
  if (k->writer) { s->closed = true; items_free(s); wake_one(&s->writer); wake_one(&s->reader); return; } // nobody reads it
  s->ended = true; if (code != 1000 && code != 1005) { s->failed = true; s->code = S("stream_failed"); s->msg = copy_to(room_of(s->inv, &s->inv->rg), (Str){why, (int64_t)n}); }
  wake_one(&s->reader);
}
static void chan_told(Str type, Str id, Str data, Str error) {
  Chan *k = chans; while (k && !(k->s && (int64_t)strlen(k->s->id) == id.n && !memcmp(k->s->id, id.p, (size_t)id.n) && k->writer == (type.p[6] == 'r' || type.p[6] == 'c'))) k = k->next;
  if (!k) return;
  if (str_eq(type, S("streamread"))) { k->s->credit++; wake_one(&k->s->reader); }
  else if (str_eq(type, S("streamitem"))) { k->s->credit = 0; chan_heard(k, data.p, (size_t)data.n, false); }
  else {
    Str code = inside(part_of(error, "code")), msg = part_of(error, "message"); Stream *s = k->s; Region *rg = room_of(s->inv, &s->inv->rg); chan_over(k, error.n ? 4000 : 1000, "", 0);
    if (error.n && !k->writer) { s->code = copy_to(rg, code); In in = {msg.p, msg.p + msg.n, rg, NULL, 0}; if (get_str(&in, &msg)) s->msg = copy_to(rg, msg); }
  }
}
static bool chans_read(void) {
  bool any = false;
  for (Chan *k = chans; k; k = k->next) {
    if (k->over || k->conn.fd < 0 || !(k->came || k->paused) || (k->s && k->s->held > AHEAD)) continue;
    k->came = k->paused = false; use(&k->conn); bool more = take_frames(); // some can be here since the answer to the handshake
    if (!more && !k->over) chan_over(k, 1006, "the engine does not know this stream any more", 45);
    while (more) {
      buf_need(&rx, 1 << 16); ssize_t g = net_recv(rx.p + rx.n, rx.cap - rx.n, MSG_DONTWAIT);
      if (g > 0) { any = true; rx.n += (size_t)g; more = take_frames(); if (k->s && k->s->held > AHEAD) { k->paused = true; break; } continue; }
      if (g < 0 && errno == EINTR) continue;
      if (g == 0 || (errno != EAGAIN && !(on->asks && errno == ENOTCONN))) { more = false; if (!k->over) chan_over(k, 1006, "the connection of the stream ended", 34); }
      else break;
    }
    if (k->over) any = true;
  }
  return any;
}
static void chans_write(void) {
  for (Chan **at = &chans, *k; (k = *at);) {
    use(&k->conn);
    for (size_t to; !k->over && k->conn.fd >= 0 && tx_sent < (to = on->asks ? on->asks : tx.n);) {
      ssize_t n = net_send(tx.p + tx_sent, to - tx_sent, MSG_DONTWAIT);
      if (n > 0) tx_sent += (size_t)n; else if (errno == EINTR) continue; else { if (errno != EAGAIN && !(on->asks && errno == ENOTCONN)) chan_over(k, 1006, "", 0); break; }
    }
    if (on->asks) (void)0; else if (tx_sent == tx.n) tx_sent = tx.n = 0; else if (tx_sent > PENDING / 2) { memmove(tx.p, tx.p + tx_sent, tx.n - tx_sent); tx.n -= tx_sent; tx_sent = 0; }
    if (k->s && k->s->full && tx.n <= PENDING) wake_one(&k->s->reader);
    if (k->closing && (!tx.n || k->over)) {
      *at = k->next; chans_n--; line_close();
      free(tx.p); free(rx.p); free(whole.p); tx = (Buf){0}; use(conns); free(k); continue;
    }
    at = &k->next;
  }
  use(conns);
}
static void chans_poll(struct pollfd *w) {
  Conn *was = on;
  for (Chan *k = chans; k; k = k->next) { use(&k->conn); *w++ = (struct pollfd){k->over ? -1 : sock, (short)((k->s && k->s->held > AHEAD ? 0 : POLLIN) | (tx_sent < (on->asks ? on->asks : tx.n) ? POLLOUT : 0)), 0}; }
  use(was);
}
static void chans_look(const struct pollfd *w) { for (Chan *k = chans; k; k = k->next, w++) if (w->revents & ~POLLOUT) k->came = true; }
static int64_t real_ms(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return (int64_t)t.tv_sec * 1000 + t.tv_nsec / 1000000; }
static void late(Conn *lost) { // the calls of a connection that is over, or those that wait too long
  int64_t now = tick_ms();
  for (int32_t i = 0; i < slots_n; i++) {
    Slot *q = &slots[i]; if (!q->used || q->done || (lost ? q->inv->conn != lost : q->until >= now) || left(q)) continue;
    settle(q, (Reply){.code = lost ? S("engine_lost") : S("TIMEOUT"), .msg = lost ? S("the connection to the engine ended") : S("invocation timed out")});
  }
}
// The engine can take the connection and then refuse the worker, so only one that lasted makes the next wait short again.
// Twice as long each time, up to 2 s, and not at the same moment as all other workers.
static void dial_later(void) { on->next = real_ms() + on->wait + (tick_ms() * 7919 + getpid()) % (on->wait / 4 + 1); on->wait = on->wait < 1000 ? on->wait * 2 : 2000; }
static void down(void) {
  if (helper) _exit(0);
  if (on->since) { if (real_ms() - on->since > 1000) on->wait = 100; dial_later(); on->since = 0; }
  line_close(); on->up = false; obs_down(on); late(on); run_ready(); tx.n = 0; }
// Whoever ends a whole group of processes may say so twice: once to all, and again to those that outlived their shell. Only
// a second Ctrl+C means "now"; for anybody else that is SIGKILL.
static void on_stop(int s) { static volatile sig_atomic_t told; if (s == SIGINT || !told) stop = 1; told = 1; }
static int run_program(void) {
  static Invocation v; static Region rg; static void *land[LAND]; static Ctx c;
  c = (Ctx){.rg = &rg, .inv = &v, .catch = land}; joins(&v);
  if (MARK(land)) { show(); fprintf(stderr, "%.*s: %.*s\n", (int)c.fail_code.n, c.fail_code.p, (int)c.fail_msg.n, c.fail_msg.p); draws_show(); return 1; }
  cur = &c; step_limit = 1 << 30; if (parts[0]->places && (!test_run || test_real)) parts[0]->places(&c);
  if (!c.err) hold_part(&c);
  if (!c.err) parts[0]->program(&c); cur = NULL; show(); logs_write();
  if (c.err) { threw(&c, parts[0], getenv("III_TEST") ? "the test" : "main"); draws_show(); return 1; }
  return 0;
}
static int code; static void *first_sp;
static void on_main_stack(void) { code = serve(); iii_switch(&main_sp, first_sp); }
static int args_n; static char **args_;
int64_t args_len(Ctx *c, int l) { (void)c; (void)l; return args_n > 1 ? args_n - 1 : 0; }
Str args_at(Ctx *c, int64_t i, int l) { (void)c; (void)l; return (Str){args_[i + 1], (int64_t)strlen(args_[i + 1])}; }
// What is in the file of `--config`, and nothing without one.
Str seed_text(Ctx *c, int l) {
  (void)l; const char *at = NULL; for (int i = 1; i < args_n; i++) { if (!strcmp(args_[i], "--config") && i + 1 < args_n) at = args_[i + 1]; else if (!strncmp(args_[i], "--config=", 9)) at = args_[i] + 9; }
  if (!at) return (Str){0};
  FILE *f = fopen(at, "rb"); if (!f) iii_fail(c, S("config"), S("the file of `--config` can not be read"));
  static char b[1 << 20]; size_t n = fread(b, 1, sizeof b, f); bool all = n < sizeof b && !ferror(f); fclose(f);
  if (!all) iii_fail(c, S("config"), S("the file of `--config` can not be read, or has more than 1 MiB"));
  return copy_to(c->rg, (Str){b, (int64_t)n});
}
int main(int argc, char **argv) {
  args_n = argc; args_ = argv;
  // `--url` says where the engine is, as `III_URL` does.
  for (int i = 1; i < argc; i++) { if (!strcmp(argv[i], "--url") && i + 1 < argc) setenv("III_URL", argv[i + 1], 1); else if (!strncmp(argv[i], "--url=", 6)) setenv("III_URL", argv[i] + 6, 1); }
  main_stack = mmap(NULL, MAIN, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0); if (main_stack == MAP_FAILED) abort();
  mprotect(main_stack, GUARD + SOFT, PROT_NONE); watch();
  iii_switch(&first_sp, stack_top(main_stack, MAIN, on_main_stack)); return code;
}
static int64_t place_from(Ctx *c) { return c->inv && c->inv->conn && c->inv->conn->part ? 256 * (int64_t)(c->inv->conn - conns) : 0; }
static void load_all(void) {
  static Region rg; static Invocation v; static void *land[LAND]; static Ctx c; c = (Ctx){.rg = &rg, .inv = &v, .catch = land};
  if (MARK(land)) { fprintf(stderr, "%.*s: %.*s\n", (int)c.fail_code.n, c.fail_code.p, (int)c.fail_msg.n, c.fail_msg.p); exit(1); }
  for (int i = 0; i < parts_n; i++) if (parts[i]->load) parts[i]->load(&c);
  region_drop(&rg);
}
static int serve(void) {
  const char *seed = getenv("III_TEST_SEED"), *mesh = getenv("III_TEST_MESH");
  if (seed) { draw_begin(); test_run = true; test_real = getenv("III_TEST_REAL") != NULL; test_seed = strtoull(seed, NULL, 10) * 0x9e3779b97f4a7c15ull; test_ms = 1767225600000; }
  hash_seed = rnd() | 1; hold_to = test_run ? NULL : getenv("III_HOLD_TO"); mother = getppid();
  conns = calloc((size_t)parts_n, sizeof *conns); on = conns; for (int i = 0; i < parts_n; i++) conns[i] = (Conn){.part = parts[i], .fd = -1, .wait = 100};
  load_all();
  const char *none = getenv("III_DISABLE_TRACE_PAYLOADS"), *most = getenv("III_TRACE_PAYLOAD_MAX_BYTES");
  shown_most = none && (!strcmp(none, "1") || !strcasecmp(none, "true")) ? 0 : !most || !*most ? 65536 : atoll(most) > 0 ? atoll(most) : INT64_MAX;
  const char *otel = getenv("OTEL_ENABLED"); telemetry = !test_run && !(otel && (!strcmp(otel, "false") || !strcmp(otel, "0")));
  if (parts[0]->program && !(test_run && mesh)) return run_program();
  struct sigaction sa = {.sa_handler = on_stop}; sigaction(SIGTERM, &sa, NULL); sigaction(SIGINT, &sa, NULL);
  id_secret = rnd() & ~0xffffull; mask_state = rnd();
  const char *cores = getenv("III_CORES"); long have = cores && *cores ? atol(cores) : sysconf(_SC_NPROCESSORS_ONLN); helpers_most = test_run ? 0 : have > 64 ? 63 : (int)have - 1;
  int all = 0; for (int i = 0; i < parts_n; i++) all += parts[i]->functions_n;
  uint32_t cap = 16; while (cap < (uint32_t)all * 2) cap *= 2; find_size(cap, NULL); Fn *fns = calloc((size_t)all + 1, sizeof *fns);
  for (int p = 0; p < parts_n; p++) for (int i = 0; i < parts[p]->functions_n; i++) { *fns = (Fn){.f = &parts[p]->functions[i], .conn = &conns[p]}; find_put(fns++); }
  loop(); return 0;
}
// A sealed worker ends with the program that holds its seal.
static void orphan(void) { if (hold_to && getppid() != mother) _exit(1); }
static void loop(void) {
  const char *url = getenv("III_URL"); if (!url || !*url) url = "ws://127.0.0.1:49134";
  struct pollfd *w = calloc((size_t)parts_n, sizeof *w); size_t w_cap = (size_t)parts_n; int64_t looked = tick_ms();
  bool leaving = false; int64_t last = 0, went = 0;
  for (;;) {
    moment++;
    if (stop && !leaving) {
      // No new calls. The ones that run have some time to end.
      const char *t = getenv("III_STOP_MS"); leaving = true; last = real_ms() + (t && *t ? atol(t) : 8000); stop = 0;
      for (int i = 0; i < parts_n; i++) { use(&conns[i]); if (on->up) for (int k = 0; k < on->part->functions_n; k++) { const char *id = on->part->functions[k].id; size_t at = frame_begin(); put_lit(&tx, "{\"type\":\"unregisterfunction\",\"id\":\""); put_raw(&tx, id, strlen(id)); put_lit(&tx, "\"}"); frame_end(at, 1); } }
      while (offers) { use(offers->conn); offer_over(NULL, (Str){offers->f->id, (int64_t)strlen(offers->f->id)}); }
    }
    if (leaving && !over && !calls_run()) { over = true; for (int i = 0; i < parts_n; i++) { use(&conns[i]); if (on->up && on->part->stop) life(on->part->stop); } run_ready(); }
    if (leaving && (stop || (over && !calls_run()) || real_ms() > last)) { for (int i = 0; i < parts_n; i++) { use(&conns[i]); if (on->up) { trace_tell(true); flush(); line_close(); } } return; }
    bool idle_ = true;
    for (int i = 0; i < parts_n; i++) {
      use(&conns[i]); w[i] = (struct pollfd){-1, POLLIN, 0};
      if (!on->up) {
        if (real_ms() < on->next) continue;
        if (!dial(url, false)) { dial_later(); continue; }
        on->since = real_ms(); on->up = take_frames(); idle_ = false;
      } else {
        ssize_t g = net_recv(rx.p + rx.n, rx.cap - rx.n, MSG_DONTWAIT);
        if (g > 0) { rx.n += (size_t)g; if (rx.cap - rx.n < 65536) buf_need(&rx, 1 << 18); on->up = take_frames(); idle_ = false; }
        else if (g == 0 || (errno != EAGAIN && errno != EINTR)) on->up = false;
      }
      if (!on->up) down(); else w[i].fd = sock;
    }
    if (chans && chans_read()) idle_ = false;
    if (helpers_n && helpers_read()) idle_ = false;
    // What just came goes first, and its answers go out. What rests gets half of the time when more comes without end.
    if (resting && !ready && (idle_ || mono() > went + TICK * 1000)) { rested(); run_ready(); went = mono(); } else run_ready();
    if (chans) chans_write();
    if (test_hold && (waits_woke || !waits_n || real_ms() >= test_hold)) { test_hold = 0; size_t at = frame_begin(); if (waits_woke) put_int(&tx, test_ms); else put_lit(&tx, waits_n ? "~" : "-"); frame_end(at, 10); }
    while (test_ping) { test_ping--; size_t at = frame_begin(); put_int(&tx, test_ms); frame_end(at, 10); }
    bool tell = telemetry && tick_ms() - told_at >= 100; if (tell) told_at = tick_ms();
    for (int i = 0; i < parts_n; i++) { use(&conns[i]); if (telemetry && on->up) trace_tell(tell); if (on->up && tx.n && !flush()) { on->up = false; down(); w[i].fd = -1; } }
    int left = naps_wake(leaving ? 20 : 1000); if (ready) continue;
    for (int i = 0; i < parts_n; i++) if (telemetry && conns[i].up && (conns[i].spans.n || conns[i].logs.n) && left > 100) left = 100;
    if (resting) left = 0;
    for (int i = 0; i < parts_n; i++) if (!conns[i].up) { int64_t t = conns[i].next - real_ms(); if (t < 0) t = 0; if (t < left) left = (int)t; }
    for (Chan *k = chans; k; k = k->next) if (k->paused && !(k->s && k->s->held > AHEAD)) left = 0; // what it left is here, and no socket says so
    if (test_hold && left > 20) left = 20;
    if (idle_) { size_t m = (size_t)parts_n + chans_n, k = m; m += (size_t)(helpers_n * parts_n) + waits_n; if (m > w_cap) w = realloc(w, (w_cap = m * 2) * sizeof *w); chans_poll(w + parts_n);
      for (int h = 0; h < helpers_n; h++) for (int i = 0; i < parts_n; i++) w[k++] = (struct pollfd){helpers[h].of[i].fd, (short)(POLLIN | (helpers[h].of[i].out.n ? POLLOUT : 0)), 0};
      if (waits_n) left = waits_poll(w + k, left);
      poll(w, (nfds_t)m, left); if (chans) chans_look(w + parts_n); if (waits_n) waits_look(w + k); }
    else if (waits_n || chans) { size_t k = chans_n; if (waits_n + k > w_cap) w = realloc(w, (w_cap = (waits_n + k) * 2) * sizeof *w); chans_poll(w); if (waits_n) waits_poll(w + k, 0); poll(w, (nfds_t)(waits_n + k), 0); chans_look(w); if (waits_n) waits_look(w + k); }
    if (tick_ms() - looked > 1000) { orphan(); looked = tick_ms(); late(NULL); }
  }
}

// The fields of one object, and those of another where it has none.
Str json_over(Ctx *c, Str top, Str base, int l) {
  (void)l; static Region none; Buf b = {0}; Str k, v; In in = {top.p, top.p + top.n, &none, NULL, 0}, low = {base.p, base.p + base.n, &none, NULL, 0};
  if (!take(&low, '{')) return top.n && !str_eq(top, S("null")) ? top : base;
  if (!take(&in, '{')) return str_eq(top, S("null")) || !top.n ? base : top;
  put_c(&b, '{'); bool first = true;
  if (!take(&low, '}')) do {
    ws(&low); const char *at = low.p; if (!get_str(&low, &k)) break;
    Str name = {at, low.p - at}; if (!take(&low, ':') || !get_skip(&low, &v)) break;
    Str own = part_raw(top, name); if (own.n) v = own;
    if (!first) put_c(&b, ',');
    first = false; put_raw(&b, name.p, (size_t)name.n); put_c(&b, ':'); put_raw(&b, v.p, (size_t)v.n);
  } while (take(&low, ','));
  if (!take(&in, '}')) do {
    ws(&in); const char *at = in.p; if (!get_str(&in, &k)) break;
    Str name = {at, in.p - at}; if (!take(&in, ':') || !get_skip(&in, &v)) break;
    if (part_raw(base, name).n) continue;
    if (!first) put_c(&b, ',');
    first = false; put_raw(&b, name.p, (size_t)name.n); put_c(&b, ':'); put_raw(&b, v.p, (size_t)v.n);
  } while (take(&in, ','));
  put_c(&b, '}'); Str r = str_of_buf(c, b.p, b.n); free(b.p); return r;
}

// ── regular expressions: all ways through the pattern go side by side, one byte of the text at a time
typedef struct { int32_t *dense, *sparse; int64_t *caps; int32_t n; } Ways;
typedef struct { Ways a, b; int32_t *stack; int64_t *now, *best; int32_t slots; } Search;
static bool re_word(Str s, int64_t i) { if (i < 0 || i >= s.n) return false; uint8_t b = (uint8_t)s.p[i]; return b >= 0x80 || b == '_' || (b >= '0' && b <= '9') || ((b | 32) >= 'a' && (b | 32) <= 'z'); }
static bool re_look(int32_t k, Str s, int64_t i) {
  bool w = re_word(s, i - 1), x = re_word(s, i);
  switch (k) {
  case 0: return i == 0; case 1: return i == s.n; case 2: return i == 0 || s.p[i - 1] == '\n'; case 3: return i == s.n || s.p[i] == '\n';
  case 4: return i == 0 || s.p[i - 1] == '\n' || (s.p[i - 1] == '\r' && (i == s.n || s.p[i] != '\n'));
  case 5: return i == s.n || s.p[i] == '\r' || (s.p[i] == '\n' && (i == 0 || s.p[i - 1] != '\r'));
  case 6: return w != x; case 7: return w == x; case 8: return !w && x; case 9: return w && !x; case 10: return !w; default: return !x;
  }
}
static void re_add(const Re *re, Search *q, Ways *w, int32_t from, Str s, int64_t i) {
  // On the stack: a state, or -1 with a slot and what was in it.
  int32_t *st = q->stack; int64_t n = 0; const int32_t *p = re->prog; st[n++] = from;
  while (n) {
    int32_t x = st[--n];
    if (x == -1) { int32_t slot = st[--n]; uint32_t lo = (uint32_t)st[--n], hi = (uint32_t)st[--n]; q->now[slot] = (int64_t)((uint64_t)hi << 32 | lo); continue; }
    uint32_t k = (uint32_t)w->sparse[x]; if (k < (uint32_t)w->n && w->dense[k] == x) continue;
    w->sparse[x] = w->n; w->dense[w->n] = x;
    int64_t *caps = w->caps + (int64_t)w->n * q->slots; w->n++;
    switch (p[x]) {
    case 0: case 1: case 6: memcpy(caps, q->now, (size_t)q->slots * sizeof *caps); break;
    case 2: if (re_look(p[x + 1], s, i)) st[n++] = p[x + 2]; break;
    case 3: for (int32_t j = p[x + 1]; j > 0; j--) st[n++] = p[x + 1 + j]; break;
    case 4: if (p[x + 1] < q->slots) { uint64_t was = (uint64_t)q->now[p[x + 1]]; st[n++] = (int32_t)(was >> 32); st[n++] = (int32_t)was; st[n++] = p[x + 1]; st[n++] = -1; q->now[p[x + 1]] = i; } st[n++] = p[x + 2]; break;
    default: break;
    }
  }
}
static bool re_find(const Re *re, Search *q, Str s, int64_t from) {
  const int32_t *p = re->prog; bool found = false; Ways *a = &q->a, *b = &q->b; a->n = 0;
  for (int64_t i = from;; i++) {
    if (!a->n) { if (found || (re->anchored && i > 0)) break; while (i < s.n && !re->first[(uint8_t)s.p[i]]) i++; if (i == s.n && !re->first[0] && from < s.n) { bool any = true; for (int j = 0; j < 256 && any; j++) any = re->first[j]; if (!any) break; } }
    if (!found && !(re->anchored && i > 0)) { for (int32_t j = 0; j < q->slots; j++) q->now[j] = -1; re_add(re, q, a, re->start, s, i); }
    b->n = 0; int32_t h = i < s.n ? (uint8_t)s.p[i] : -1;
    for (int32_t j = 0; j < a->n; j++) {
      int32_t x = a->dense[j], to = -1; int64_t *caps = a->caps + (int64_t)j * q->slots;
      if (p[x] == 6) { memcpy(q->best, caps, (size_t)q->slots * sizeof *caps); found = true; break; }
      if (p[x] == 0) { if (h >= p[x + 1] && h <= p[x + 2]) to = p[x + 3]; }
      else if (p[x] == 1) for (int32_t k = p[x + 1], *t = (int32_t *)p + x + 2; k > 0; k--, t += 3) if (h >= t[0] && h <= t[1]) { to = t[2]; break; }
      if (to >= 0) { memcpy(q->now, caps, (size_t)q->slots * sizeof *caps); re_add(re, q, b, to, s, i + 1); }
    }
    Ways *t = a; a = b; b = t;
    if (i >= s.n) break;
  }
  return found;
}
// What a search works with is kept for the next one: for a pattern with classes such as `\p{L}` it is a megabyte. Nothing else
// runs while the runtime searches. What is in it may be old: `re_add` checks that.
static Search re_ready(const Re *re, int32_t slots) {
  static int32_t *m; static int64_t *k; static size_t m_cap, k_cap;
  size_t n = (size_t)re->size, ints = n * 8 + 8, longs = (n * 2 + 2) * (size_t)slots; Search q; q.slots = slots;
  if (ints > m_cap) { free(m); m = calloc(m_cap = ints, sizeof *m); if (!m) abort(); }
  if (longs > k_cap) { free(k); k = malloc((k_cap = longs) * sizeof *k); if (!k) abort(); }
  q.a.dense = m; q.a.sparse = m + n; q.b.dense = m + 2 * n; q.b.sparse = m + 3 * n; q.stack = m + 4 * n;
  q.a.caps = k; q.b.caps = k + n * (size_t)slots; q.now = k + 2 * n * (size_t)slots; q.best = q.now + slots; return q;
}
bool re_is(Ctx *c, const Re *re, Str s) {
  if (re->next) {
    uint32_t at = 0; const uint16_t *t = re->next; const uint8_t *cls = re->cls, *end = re->end; uint32_t k = (uint32_t)re->k;
    if (end[0]) return end[0] == 1;
    for (int64_t i = 0; i < s.n; i++) { at = t[at * k + cls[(uint8_t)s.p[i]]]; if (end[at]) return end[at] == 1; }
    return end[t[at * k + k - 1]] == 1;
  }
  (void)c; Search q = re_ready(re, 2); return re_find(re, &q, s, 0);
}
/// Where each match and its groups start and end, `groups * 2` numbers for each.
int64_t *re_scan(Ctx *c, const Re *re, Str s, bool all, int64_t *n) {
  *n = 0; if (re->next && !re_is(c, re, s)) return NULL;
  int32_t w = re->groups * 2; int64_t cap = all ? 8 : 1, from = 0, last = -1; int64_t *out = alloc(c, (size_t)(cap * w) * sizeof *out);
  Search q = re_ready(re, w);
  while (from <= s.n && re_find(re, &q, s, from)) {
    int64_t a = q.best[0], z = q.best[1];
    // Nothing, right after a match, is not one more.
    if (a == z && z == last) { from = z + 1; while (from < s.n && ((uint8_t)s.p[from] & 0xC0) == 0x80) from++; continue; }
    if (*n == cap) { int64_t *more = alloc(c, (size_t)(cap * 2 * w) * sizeof *out); memcpy(more, out, (size_t)(cap * w) * sizeof *out); out = more; cap *= 2; }
    memcpy(out + *n * w, q.best, (size_t)w * sizeof *out); ++*n; last = z; from = z;
    if (!all) break;
  }
  return out;
}
